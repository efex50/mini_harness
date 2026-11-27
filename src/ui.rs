use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use tokio::sync::mpsc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::acp::AcpSession;
use crate::acp::callbacks::{HarnessEvent, PendingPermission, PermissionDecision};
use crate::acp::types::ModelInfo;
use crate::backends::{
    BackendProvider, catalog_models_for, find_backend, merge_models, picker_backends,
};
use crate::config::{BackendPreset, PermissionMode, parse_backend_name};
use crate::fleet::ctl::{
    FleetClientTarget, FleetListSnapshot, fetch_fleet_list, resolve_fleet_client_target,
};
use crate::history::{HistoryEntry, HistoryStore};
pub use crate::session::*;
use crate::settings::{
    DEFAULT_COMPACT_TIMEOUT_SECS, HarnessSettings, default_settings_path,
    format_advisor_model_setting, format_compact_model_setting, load_settings, parse_model_spec,
    save_settings,
};
use crate::tools::WorkspaceGuard;
use crate::tools::ls::{LsArgs, run_ls};
use crate::tools::read::{ReadArgs, run_read};
use crate::tools::shell::{ShellArgs, run_shell};
use crate::tools::subagent::{SubagentArgs, run_subagent};

pub(crate) const THINKING_EMOJIS: &[&str] = &["🤔 💭", "🧠 ✨", "💡 ⚡", "🔮 💭", "✨ 🧠", "⚡ 💡"];
const TOOL_EMOJIS: &[&str] = &["🔧", "⚙️", "🛠️", "⚡"];

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> anyhow::Result<Self> {
        enable_raw_mode()?;
        if let Err(err) = execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TranscriptKind {
    User,
    Assistant,
    Thought,
    Tool,
    Blocked,
    System,
    Error,
}

struct TranscriptEntry {
    kind: TranscriptKind,
    text: String,
}

struct ModelPicker {
    backends: Vec<&'static dyn BackendProvider>,
    backend_idx: usize,
    model_idx: usize,
    reasoning_idx: usize,
    active_live_models: Vec<ModelInfo>,
    active_backend: BackendPreset,
    active_model: Option<String>,
    active_reasoning: Option<String>,
    active_live_reasoning: Vec<ModelInfo>,
    active_has_live_config: bool,
    preferred_reasoning: Option<String>,
}

impl ModelPicker {
    async fn open(session: Option<&AcpSession>, switcher: &SessionSwitcher) -> Self {
        let (
            active_backend,
            active_live_models,
            active_model,
            active_reasoning,
            active_live_reasoning,
            active_has_live_config,
        ) = match session {
            Some(sess) => {
                let active_backend = sess.backend_preset();
                let models_lock = sess.models();
                let models_guard = models_lock.read().await;
                (
                    active_backend,
                    models_guard.available.clone(),
                    models_guard.current_model.clone(),
                    models_guard.current_reasoning.clone(),
                    models_guard.available_reasoning.clone(),
                    models_guard.has_config_options,
                )
            }
            None => (
                switcher.base_config.backend,
                Vec::new(),
                switcher.base_config.model.clone(),
                switcher.base_config.reasoning.clone(),
                Vec::new(),
                false,
            ),
        };

        Self::from_state(
            active_backend,
            active_live_models,
            active_model,
            active_reasoning,
            active_live_reasoning,
            active_has_live_config,
        )
    }

    fn from_state(
        active_backend: BackendPreset,
        active_live_models: Vec<ModelInfo>,
        active_model: Option<String>,
        active_reasoning: Option<String>,
        active_live_reasoning: Vec<ModelInfo>,
        active_has_live_config: bool,
    ) -> Self {
        let backends = picker_backends();
        let backend_idx = backends
            .iter()
            .position(|b| backends_equivalent(b.preset(), active_backend))
            .unwrap_or(0);

        let mut picker = Self {
            backends,
            backend_idx,
            model_idx: 0,
            reasoning_idx: 0,
            active_live_models,
            active_backend,
            active_model,
            preferred_reasoning: active_reasoning.clone(),
            active_reasoning,
            active_live_reasoning,
            active_has_live_config,
        };

        picker.model_idx = picker.default_model_idx_for_selected_backend();
        picker.sync_reasoning_for_selection();
        picker
    }

    fn selected_backend(&self) -> Option<&'static dyn BackendProvider> {
        self.backends.get(self.backend_idx).copied()
    }

    fn models_for_selected_backend(&self) -> Vec<ModelInfo> {
        let Some(backend) = self.selected_backend() else {
            return Vec::new();
        };
        let preset = backend.preset();
        if backends_equivalent(preset, self.active_backend) {
            merge_models(self.active_live_models.clone(), preset)
        } else {
            catalog_models_for(preset)
        }
    }

    fn default_model_idx_for_selected_backend(&self) -> usize {
        let Some(backend) = self.selected_backend() else {
            return 0;
        };
        if backends_equivalent(backend.preset(), self.active_backend)
            && let Some(cur) = self.active_model.as_deref()
            && let Some(pos) = self
                .models_for_selected_backend()
                .iter()
                .position(|m| m.id == cur)
        {
            return pos;
        }
        0
    }

    fn selected_model_id(&self) -> Option<String> {
        self.models_for_selected_backend()
            .get(self.model_idx)
            .map(|m| m.id.clone())
    }

    fn reasoning_levels_for_selection(&self) -> Vec<ModelInfo> {
        let Some(backend) = self.selected_backend() else {
            return Vec::new();
        };
        let preset = backend.preset();
        let model_id = self.selected_model_id();
        if backends_equivalent(preset, self.active_backend)
            && self.active_model.as_deref() == model_id.as_deref()
        {
            reasoning_levels_for_session(
                preset,
                model_id.as_deref(),
                &self.active_live_reasoning,
                self.active_has_live_config,
            )
        } else {
            crate::backends::reasoning_levels_for(preset, model_id.as_deref())
        }
    }

    fn selected_reasoning_id(&self) -> Option<String> {
        self.reasoning_levels_for_selection()
            .get(self.reasoning_idx)
            .map(|r| r.id.clone())
    }

    fn sync_reasoning_for_selection(&mut self) {
        let levels = self.reasoning_levels_for_selection();
        if levels.is_empty() {
            self.reasoning_idx = 0;
            return;
        }
        let find_ci = |target: &str| {
            levels
                .iter()
                .position(|r| r.id.eq_ignore_ascii_case(target))
        };
        self.reasoning_idx = self
            .preferred_reasoning
            .as_deref()
            .and_then(find_ci)
            .or_else(|| self.active_reasoning.as_deref().and_then(find_ci))
            .or_else(|| find_ci("default"))
            .or_else(|| find_ci("medium"))
            .or_else(|| find_ci("high"))
            .unwrap_or(0);
    }

    fn move_reasoning_left(&mut self) {
        let levels = self.reasoning_levels_for_selection();
        if !levels.is_empty() {
            self.reasoning_idx = if self.reasoning_idx == 0 {
                levels.len() - 1
            } else {
                self.reasoning_idx - 1
            };
            self.preferred_reasoning = Some(levels[self.reasoning_idx].id.clone());
        }
    }

    fn move_reasoning_right(&mut self) {
        let levels = self.reasoning_levels_for_selection();
        if !levels.is_empty() {
            self.reasoning_idx = (self.reasoning_idx + 1) % levels.len();
            self.preferred_reasoning = Some(levels[self.reasoning_idx].id.clone());
        }
    }

    fn switch_backend(&mut self, forward: bool) {
        if self.backends.is_empty() {
            return;
        }
        self.backend_idx = if forward {
            (self.backend_idx + 1) % self.backends.len()
        } else if self.backend_idx == 0 {
            self.backends.len() - 1
        } else {
            self.backend_idx - 1
        };
        self.model_idx = self.default_model_idx_for_selected_backend();
        self.sync_reasoning_for_selection();
    }

    fn switch_backend_prev(&mut self) {
        self.switch_backend(false);
    }

    fn switch_backend_next(&mut self) {
        self.switch_backend(true);
    }

    fn move_model_up(&mut self) {
        let count = self.models_for_selected_backend().len();
        if count > 0 {
            self.model_idx = if self.model_idx == 0 {
                count - 1
            } else {
                self.model_idx - 1
            };
            self.sync_reasoning_for_selection();
        }
    }

    fn move_model_down(&mut self) {
        let count = self.models_for_selected_backend().len();
        if count > 0 {
            self.model_idx = (self.model_idx + 1) % count;
            self.sync_reasoning_for_selection();
        }
    }
}

struct TuiApp {
    transcript: Vec<TranscriptEntry>,
    scroll_offset: usize,
    follow_tail: bool,
    last_viewport_height: usize,
    last_max_scroll: usize,
    last_total_lines: usize,
    unseen_new_lines: usize,
    mouse_capture: bool,
    pending_pager: bool,
    input: String,
    cursor: usize,
    suggestion_idx: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    draft_input: String,
    busy: bool,
    switching: bool,
    switch_task: Option<tokio::task::JoinHandle<()>>,
    busy_since: Option<Instant>,
    busy_activity: Option<String>,
    spinner_idx: usize,
    pending_permission: Option<PendingPermission>,
    model_picker: Option<ModelPicker>,
    should_quit: bool,
    show_thoughts: bool,
    backend_label: String,
    remote_addr: Option<String>,
    events_closed: bool,
    workers_panel_open: bool,
    workers_snapshot: Option<Result<FleetListSnapshot, String>>,
    workers_last_refresh: Option<Instant>,
    workers_refresh_in_flight: bool,
    workers_server_label: String,
}

impl TuiApp {
    fn new(backend_label: String, remote_addr: Option<String>, show_thoughts: bool) -> Self {
        let mut app = Self {
            transcript: Vec::new(),
            scroll_offset: 0,
            follow_tail: true,
            last_viewport_height: 10,
            last_max_scroll: 0,
            last_total_lines: 0,
            unseen_new_lines: 0,
            mouse_capture: true,
            pending_pager: false,
            input: String::new(),
            cursor: 0,
            suggestion_idx: 0,
            history: Vec::new(),
            history_idx: None,
            draft_input: String::new(),
            busy: false,
            switching: false,
            switch_task: None,
            busy_since: None,
            busy_activity: None,
            spinner_idx: 0,
            pending_permission: None,
            model_picker: None,
            should_quit: false,
            show_thoughts,
            backend_label,
            remote_addr,
            events_closed: false,
            workers_panel_open: false,
            workers_snapshot: None,
            workers_last_refresh: None,
            workers_refresh_in_flight: false,
            workers_server_label: String::new(),
        };
        app.push_entry(
            TranscriptKind::System,
            "mini_harness ready. Type a prompt, /help for commands, or Ctrl+P for backend/model picker.".to_string(),
        );
        app
    }

    fn busy_indicator(&self) -> (&'static str, &str, f32) {
        let activity = self.busy_activity.as_deref().unwrap_or("Thinking");
        let emoji = if activity.starts_with("Tool:") {
            TOOL_EMOJIS[self.spinner_idx % TOOL_EMOJIS.len()]
        } else {
            THINKING_EMOJIS[self.spinner_idx % THINKING_EMOJIS.len()]
        };
        let elapsed = self
            .busy_since
            .map(|t| t.elapsed().as_secs_f32())
            .unwrap_or(0.0);
        (emoji, activity, elapsed)
    }

    fn push_entry(&mut self, kind: TranscriptKind, text: String) {
        self.transcript.push(TranscriptEntry { kind, text });
    }

    fn append_chunk(&mut self, kind: TranscriptKind, chunk: &str) {
        if let Some(last) = self.transcript.last_mut()
            && last.kind == kind
        {
            last.text.push_str(chunk);
            return;
        }
        self.push_entry(kind, chunk.to_string());
    }

    fn scroll_up(&mut self, lines: usize) {
        self.follow_tail = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        let next = self.scroll_offset.saturating_add(lines);
        if next >= self.last_max_scroll {
            self.scroll_offset = self.last_max_scroll;
            self.follow_tail = true;
            self.unseen_new_lines = 0;
        } else {
            self.scroll_offset = next;
            self.follow_tail = false;
            self.unseen_new_lines = self
                .unseen_new_lines
                .min(self.last_max_scroll.saturating_sub(next));
        }
    }

    fn jump_to_bottom(&mut self) {
        self.follow_tail = true;
        self.scroll_offset = self.last_max_scroll;
        self.unseen_new_lines = 0;
    }

    fn clear_transcript(&mut self) {
        self.transcript.clear();
        self.scroll_offset = 0;
        self.follow_tail = true;
        self.last_total_lines = 0;
        self.last_max_scroll = 0;
        self.unseen_new_lines = 0;
    }

    fn handle_harness_event(&mut self, ev: HarnessEvent) {
        match ev {
            HarnessEvent::AgentChunk(chunk) => {
                self.busy_activity = Some("Responding".to_string());
                self.append_chunk(TranscriptKind::Assistant, &chunk);
            }
            HarnessEvent::ThoughtChunk(chunk) => {
                self.busy_activity = Some("Thinking".to_string());
                self.append_chunk(TranscriptKind::Thought, &chunk);
            }
            HarnessEvent::ToolCall { title, status, .. } => {
                self.busy_activity = Some(format!("Tool: {title}"));
                self.push_entry(TranscriptKind::Tool, format!("[tool] {title} ({status})"));
            }
            HarnessEvent::ToolUpdate { title, status, .. } => {
                let status_str = status.as_deref().unwrap_or("");
                if matches!(status_str, "completed" | "failed" | "error" | "cancelled") {
                    let title_str = title.as_deref().unwrap_or("tool");
                    self.push_entry(
                        TranscriptKind::Tool,
                        format!("[tool] {title_str} ({status_str})"),
                    );
                }
            }
            HarnessEvent::BlockedBuiltinTool { title, .. } => {
                self.push_entry(
                    TranscriptKind::Blocked,
                    format!("[blocked built-in tool] {title}"),
                );
            }
            HarnessEvent::HarnessToolExecuted {
                name,
                summary,
                is_error,
            } => {
                let kind = if is_error {
                    TranscriptKind::Error
                } else {
                    TranscriptKind::Tool
                };
                self.push_entry(kind, format!("[harness:{name}] {summary}"));
            }
            HarnessEvent::PermissionPrompt(pending) => {
                if let Some(prev) = self.pending_permission.take() {
                    respond_permission(prev, PermissionDecision::Reject);
                }
                self.pending_permission = Some(pending);
            }
            HarnessEvent::Status(status) => {
                self.push_entry(TranscriptKind::System, format!("[status] {status}"));
            }
            HarnessEvent::Error(err) => {
                self.push_entry(TranscriptKind::Error, format!("[error] {err}"));
            }
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }

    fn build_wrapped_lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        for entry in &self.transcript {
            if entry.kind == TranscriptKind::Thought && !self.show_thoughts {
                continue;
            }
            let (prefix, prefix_style, body_style) = match entry.kind {
                TranscriptKind::User => (
                    "You: ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                    Style::default().fg(Color::White),
                ),
                TranscriptKind::Assistant => (
                    "Assistant: ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                    Style::default().fg(Color::White),
                ),
                TranscriptKind::Thought => (
                    "[thought] ",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                ),
                TranscriptKind::Tool => (
                    "",
                    Style::default().fg(Color::Blue),
                    Style::default().fg(Color::Blue),
                ),
                TranscriptKind::Blocked => (
                    "",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                    Style::default().fg(Color::Yellow),
                ),
                TranscriptKind::System => (
                    "",
                    Style::default().fg(Color::Magenta),
                    Style::default().fg(Color::Gray),
                ),
                TranscriptKind::Error => (
                    "",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    Style::default().fg(Color::Red),
                ),
            };

            let mut first = true;
            for raw_line in entry.text.split('\n') {
                let initial_prefix = if first { prefix } else { "" };
                first = false;
                wrap_single_line(
                    initial_prefix,
                    prefix_style,
                    raw_line,
                    body_style,
                    width,
                    &mut out,
                );
            }
            if entry.text.is_empty() && !prefix.is_empty() {
                out.push(Line::from(Span::styled(prefix.to_string(), prefix_style)));
            }
        }
        if self.busy {
            let (emoji, activity, elapsed) = self.busy_indicator();
            out.push(Line::from(vec![
                Span::styled(
                    format!("{emoji} "),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{activity}... ({elapsed:.1}s)"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        out
    }

    fn render(
        &mut self,
        frame: &mut ratatui::Frame<'_>,
        session: Option<&AcpSession>,
        switcher: &SessionSwitcher,
    ) {
        let area = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(5),
                Constraint::Length(3),
            ])
            .split(area);

        self.render_header(frame, chunks[0], session, switcher);
        if self.workers_panel_open && area.width >= 68 {
            let body = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(36), Constraint::Length(36)])
                .split(chunks[1]);
            self.render_transcript(frame, body[0]);
            self.render_workers_panel(frame, body[1]);
        } else {
            self.render_transcript(frame, chunks[1]);
        }
        self.render_input(frame, chunks[2]);

        if self.pending_permission.is_none() && self.model_picker.is_none() {
            let suggestions = compute_slash_suggestions(self, session, switcher);
            if !suggestions.is_empty() {
                let selected = self.suggestion_idx.min(suggestions.len() - 1);
                render_suggestions_popup(frame, chunks[2], &suggestions, selected);
            }
        }

        if let Some(picker) = &self.model_picker {
            render_model_picker(frame, area, picker);
        }

        if let Some(perm) = &self.pending_permission {
            render_permission_modal(frame, area, perm);
        }
    }

    fn render_header(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        session: Option<&AcpSession>,
        switcher: &SessionSwitcher,
    ) {
        let short_sid: String = match session.map(|s| s.session_id()) {
            Some(sid) if !sid.is_empty() => sid.chars().take(8).collect(),
            _ => "-".to_string(),
        };
        let agent = session.map(|s| s.agent_name()).unwrap_or("-");
        let model = read_current_model(session);
        let reasoning = read_current_reasoning(session);
        let mode = session
            .map(|s| read_permission_mode(Some(s)))
            .unwrap_or(switcher.base_config.permission);
        let mode_str = permission_mode_label(mode);
        let allow_tools = session
            .map(|s| s.allow_agent_tools())
            .unwrap_or(switcher.base_config.allow_agent_tools);

        let mut spans = vec![
            Span::styled(
                "mini_harness",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(" | backend: {}", self.backend_label)),
        ];
        if let Some(addr) = &self.remote_addr {
            spans.push(Span::styled(
                format!(" (remote: {addr})"),
                Style::default().fg(Color::Magenta),
            ));
        }
        spans.push(Span::raw(format!(" | agent: {agent}")));
        spans.push(Span::raw(" | model: "));
        spans.push(Span::styled(
            model,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        if let Some(level) = reasoning {
            spans.push(Span::styled(
                format!(" [{level}]"),
                Style::default().fg(Color::Magenta),
            ));
        }
        spans.push(Span::raw(format!(" | sid: {short_sid}")));
        spans.push(Span::raw(" | mode: "));
        spans.push(Span::styled(
            mode_str,
            Style::default()
                .fg(if mode == PermissionMode::Plan {
                    Color::LightBlue
                } else {
                    Color::Yellow
                })
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(" | built-in tools: "));
        if allow_tools {
            spans.push(Span::styled(
                "ALLOWED",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                "BLOCKED",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if let Some(sess) = session {
            spans.push(Span::raw(" | "));
            spans.push(Span::styled(
                sess.usage_stats().status_fragment(),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if self.busy {
            let (emoji, activity, elapsed) = self.busy_indicator();
            spans.push(Span::styled(
                format!(" | {emoji} {activity} {elapsed:.1}s"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let header = Paragraph::new(Line::from(spans))
            .block(Block::default().borders(Borders::ALL).title(" Status "));
        frame.render_widget(header, area);
    }

    fn render_transcript(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let inner_width = area.width.saturating_sub(2).max(1) as usize;
        let viewport_height = area.height.saturating_sub(2) as usize;
        self.last_viewport_height = viewport_height.max(1);

        let lines = self.build_wrapped_lines(inner_width);
        let total_lines = lines.len();
        let max_scroll = total_lines.saturating_sub(viewport_height);

        if self.follow_tail {
            self.scroll_offset = max_scroll;
            self.unseen_new_lines = 0;
        } else {
            if total_lines > self.last_total_lines {
                self.unseen_new_lines = self
                    .unseen_new_lines
                    .saturating_add(total_lines - self.last_total_lines);
            }
            self.scroll_offset = self.scroll_offset.min(max_scroll);
            if self.scroll_offset >= max_scroll {
                self.follow_tail = true;
                self.unseen_new_lines = 0;
            }
        }
        self.last_total_lines = total_lines;
        self.last_max_scroll = max_scroll;

        let block = if self.follow_tail {
            Block::default().borders(Borders::ALL).title(" Transcript ")
        } else {
            let below = max_scroll.saturating_sub(self.scroll_offset);
            let badge = if self.unseen_new_lines > 0 {
                Span::styled(
                    format!(" ↓ {} new lines (End to jump) ", self.unseen_new_lines),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Span::styled(
                    format!(" ↓ {} lines below (End to jump) ", below),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            };
            let title = Line::from(vec![
                Span::raw(format!(
                    " Transcript [scroll {}/{}] ",
                    self.scroll_offset, max_scroll
                )),
                badge.clone(),
            ]);
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_bottom(Line::from(badge).right_aligned())
        };

        let para = Paragraph::new(lines)
            .scroll((self.scroll_offset.min(u16::MAX as usize) as u16, 0))
            .block(block);
        frame.render_widget(para, area);
    }

    fn render_workers_panel(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let title = match &self.workers_snapshot {
            Some(Ok(snap)) => format!(
                " Workers ({} · ACP {}/{}) ",
                snap.workers.len(),
                snap.acp_active,
                snap.acp_max
            ),
            _ => " Workers ".to_string(),
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .title_bottom(
                Line::from(Span::styled(
                    " /workers to close ",
                    Style::default().fg(Color::DarkGray),
                ))
                .right_aligned(),
            )
            .border_style(Style::default().fg(Color::Cyan));

        let inner_width = area.width.saturating_sub(2).max(1) as usize;
        let server_label = if self.workers_server_label.is_empty() {
            "-"
        } else {
            self.workers_server_label.as_str()
        };
        let mut lines: Vec<Line<'static>> = Vec::new();

        match &self.workers_snapshot {
            None => {
                lines.push(Line::from(Span::styled(
                    "Loading workers...",
                    Style::default().fg(Color::DarkGray),
                )));
            }
            Some(Err(err)) => {
                for raw_line in err.split('\n') {
                    wrap_single_line(
                        "",
                        Style::default(),
                        raw_line,
                        Style::default().fg(Color::Red),
                        inner_width,
                        &mut lines,
                    );
                }
                lines.push(Line::default());
                wrap_single_line(
                    "",
                    Style::default(),
                    &format!("Server: {server_label}"),
                    Style::default().fg(Color::DarkGray),
                    inner_width,
                    &mut lines,
                );
                wrap_single_line(
                    "",
                    Style::default(),
                    "Hint: start mini_harness serve or set MINI_HARNESS_SERVER / MINI_HARNESS_CTL_TOKEN",
                    Style::default().fg(Color::DarkGray),
                    inner_width,
                    &mut lines,
                );
            }
            Some(Ok(snap)) if snap.workers.is_empty() => {
                lines.push(Line::from(Span::styled(
                    "No workers connected.",
                    Style::default().fg(Color::DarkGray),
                )));
                wrap_single_line(
                    "",
                    Style::default(),
                    &format!("Server: {server_label}"),
                    Style::default().fg(Color::DarkGray),
                    inner_width,
                    &mut lines,
                );
                lines.push(Line::default());
                lines.push(Line::from(Span::styled(
                    "Connect a machine:",
                    Style::default().fg(Color::DarkGray),
                )));
                wrap_single_line(
                    "",
                    Style::default(),
                    "mini_harness worker <server>",
                    Style::default().fg(Color::DarkGray),
                    inner_width,
                    &mut lines,
                );
            }
            Some(Ok(snap)) => {
                let cwd_limit = inner_width.saturating_sub(2).max(8);
                for w in &snap.workers {
                    let status_color = match w.status.to_ascii_lowercase().as_str() {
                        "idle" | "online" => Color::Green,
                        "busy" | "congested" => Color::Yellow,
                        "stale" => Color::Red,
                        _ => Color::Gray,
                    };
                    lines.push(Line::from(vec![
                        Span::styled("● ", Style::default().fg(status_color)),
                        Span::styled(
                            w.id.clone(),
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" "),
                        Span::styled(format!("({})", w.status), Style::default().fg(status_color)),
                    ]));

                    let rtt = w
                        .rtt_ms
                        .map(|ms| format!("{ms}ms"))
                        .unwrap_or_else(|| "-".to_string());
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  {}/{} · {} · {} · {}/{}",
                            w.os, w.arch, w.permission, rtt, w.active_tasks, w.inflight
                        ),
                        Style::default().fg(Color::DarkGray),
                    )));

                    if !w.tags.is_empty() {
                        lines.push(Line::from(Span::styled(
                            format!("  tags: {}", w.tags.join(", ")),
                            Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
                        )));
                    }

                    lines.push(Line::from(Span::styled(
                        format!("  {}", truncate_worker_cwd(&w.cwd, cwd_limit)),
                        Style::default().fg(Color::DarkGray),
                    )));
                    lines.push(Line::default());
                }
            }
        }

        let panel = Paragraph::new(lines).block(block);
        frame.render_widget(panel, area);
    }

    fn render_input(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let inner_width = area.width.saturating_sub(2).max(1) as usize;
        let cursor_byte = self.cursor.min(self.input.len());
        let cursor_cols = UnicodeWidthStr::width(&self.input[..cursor_byte]);
        let h_scroll = cursor_cols.saturating_sub(inner_width.saturating_sub(1));

        let mut visible_text = String::new();
        let mut col = 0usize;
        let mut used_cols = 0usize;
        let mut visible_start_col: Option<usize> = None;

        for (_, grapheme) in self.input.grapheme_indices(true) {
            let gw = UnicodeWidthStr::width(grapheme);
            if visible_start_col.is_none() {
                if col < h_scroll {
                    col += gw;
                    continue;
                }
                visible_start_col = Some(col);
            }
            if used_cols + gw > inner_width && !(gw == 0 && used_cols <= inner_width) {
                break;
            }
            visible_text.push_str(grapheme);
            used_cols += gw;
            col += gw;
        }

        let start_col = visible_start_col.unwrap_or(col);
        let input_widget = Paragraph::new(visible_text).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Input (Enter: send | Ctrl+P: models | /help | Ctrl+C: cancel/quit) "),
        );
        frame.render_widget(input_widget, area);

        if self.pending_permission.is_none()
            && self.model_picker.is_none()
            && area.width > 2
            && area.height > 2
        {
            let rel_x = cursor_cols
                .saturating_sub(start_col)
                .min(inner_width.saturating_sub(1)) as u16;
            frame.set_cursor_position((area.x + 1 + rel_x, area.y + 1));
        }
    }
}

const NOT_CONNECTED_MSG: &str =
    "Not connected yet — waiting for ACP startup (or use /backend / Ctrl+P).";

enum SwitchOutcome {
    InitialConnect(AcpSession),
    Backend { session: AcpSession, label: String },
    SessionNew { session: AcpSession, label: String },
    SessionResume { session: AcpSession, label: String },
    Compact(CompactResult),
}

type SwitchResult = Result<SwitchOutcome, (&'static str, String)>;

fn spawn_initial_connect(
    app: &mut TuiApp,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    switch_tx: &mpsc::UnboundedSender<SwitchResult>,
) {
    app.push_entry(
        TranscriptKind::System,
        format!(
            "[connect] Connecting to {}... (ACP startup logs will stream below; Ctrl+C to cancel)",
            app.backend_label
        ),
    );
    app.busy = true;
    app.switching = true;
    app.busy_since = Some(Instant::now());
    app.busy_activity = Some(format!("Connecting to {}", app.backend_label));
    app.spinner_idx = 0;

    let sw = switcher.clone();
    let g = guard.clone();
    let tx = switch_tx.clone();
    app.switch_task = Some(tokio::spawn(async move {
        let res = sw
            .connect_initial(&g)
            .await
            .map(SwitchOutcome::InitialConnect)
            .map_err(|err| ("[connect failed]", format!("{err:#}")));
        let _ = tx.send(res);
    }));
}

#[allow(clippy::too_many_arguments)]
pub async fn run_tui(
    initial_session: Option<AcpSession>,
    switcher: SessionSwitcher,
    guard: WorkspaceGuard,
    mut events: mpsc::UnboundedReceiver<HarnessEvent>,
    backend_label: String,
    remote_addr: Option<String>,
    show_thoughts: bool,
) -> anyhow::Result<()> {
    let _terminal_guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut session: Option<Arc<AcpSession>> = initial_session.map(Arc::new);
    let mut app = TuiApp::new(backend_label, remote_addr, show_thoughts);
    let mut key_stream = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(120));
    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<Result<String, String>>();
    let (local_tx, mut local_rx) = mpsc::unbounded_channel::<(TranscriptKind, String)>();
    let (switch_tx, mut switch_rx) = mpsc::unbounded_channel::<SwitchResult>();
    let (workers_tx, mut workers_rx) =
        mpsc::unbounded_channel::<Result<FleetListSnapshot, String>>();

    if let Some(ref sess) = session {
        replay_resumed_session(&mut app, sess);
    } else {
        spawn_initial_connect(&mut app, &switcher, &guard, &switch_tx);
    }

    loop {
        terminal.draw(|frame| app.render(frame, session.as_deref(), &switcher))?;
        if app.should_quit {
            break;
        }

        tokio::select! {
            maybe_term_ev = key_stream.next() => {
                match maybe_term_ev {
                    Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => {
                        handle_key_event(
                            key,
                            &mut app,
                            session.as_ref(),
                            &switcher,
                            &guard,
                            &prompt_tx,
                            &local_tx,
                            &switch_tx,
                            &workers_tx,
                        ).await;
                        if app.pending_pager {
                            app.pending_pager = false;
                            drop(key_stream);
                            run_transcript_pager(&mut app, session.as_deref(), &mut terminal);
                            key_stream = EventStream::new();
                        }
                    }
                    Some(Ok(Event::Mouse(mouse))) => {
                        handle_mouse_event(mouse, &mut app);
                    }
                    Some(Ok(Event::Resize(_, _))) => {}
                    Some(Err(err)) => {
                        app.push_entry(TranscriptKind::Error, format!("Terminal event error: {err}"));
                        break;
                    }
                    None => break,
                    _ => {}
                }
            }
            maybe_harness_ev = events.recv(), if !app.events_closed => {
                match maybe_harness_ev {
                    Some(ev) => app.handle_harness_event(ev),
                    None => {
                        app.events_closed = true;
                        app.push_entry(TranscriptKind::System, "Event stream closed.".to_string());
                    }
                }
            }
            Some(res) = prompt_rx.recv() => {
                app.busy = false;
                app.busy_since = None;
                app.busy_activity = None;
                match res {
                    Ok(note) if !note.is_empty() => {
                        app.push_entry(TranscriptKind::System, note);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        app.push_entry(TranscriptKind::Error, format!("Prompt failed: {err}"));
                    }
                }
            }
            Some(res) = switch_rx.recv() => {
                app.busy = false;
                app.switching = false;
                app.switch_task = None;
                app.busy_since = None;
                app.busy_activity = None;
                match res {
                    Ok(SwitchOutcome::InitialConnect(new_session)) => {
                        let new_arc = Arc::new(new_session);
                        if let Some(old_session) = session.replace(Arc::clone(&new_arc))
                            && let Ok(mut owned) = Arc::try_unwrap(old_session)
                        {
                            owned.shutdown().await;
                        }
                        replay_resumed_session(&mut app, &new_arc);
                        let active_model = read_current_model(Some(new_arc.as_ref()));
                        app.push_entry(
                            TranscriptKind::System,
                            format!(
                                "[connected] {} (model: {}) — ready.",
                                app.backend_label, active_model
                            ),
                        );
                    }
                    Ok(SwitchOutcome::Backend {
                        session: new_session,
                        label: new_label,
                    }) => {
                        let new_arc = Arc::new(new_session);
                        if let Some(old_session) = session.replace(Arc::clone(&new_arc))
                            && let Ok(mut owned) = Arc::try_unwrap(old_session)
                        {
                            owned.shutdown().await;
                        }
                        app.backend_label = new_label;
                        let active_model = read_current_model(Some(new_arc.as_ref()));
                        app.push_entry(
                            TranscriptKind::System,
                            format!(
                                "[backend] switched to {} (model: {})",
                                app.backend_label, active_model
                            ),
                        );
                    }
                    Ok(SwitchOutcome::SessionNew {
                        session: new_session,
                        label: new_label,
                    }) => {
                        let new_arc = Arc::new(new_session);
                        if let Some(old_session) = session.replace(Arc::clone(&new_arc))
                            && let Ok(mut owned) = Arc::try_unwrap(old_session)
                        {
                            owned.shutdown().await;
                        }
                        app.backend_label = new_label;
                        app.clear_transcript();
                        app.push_entry(
                            TranscriptKind::System,
                            format!("[session] started new session {}", new_arc.session_id()),
                        );
                    }
                    Ok(SwitchOutcome::SessionResume {
                        session: new_session,
                        label: new_label,
                    }) => {
                        let new_arc = Arc::new(new_session);
                        if let Some(old_session) = session.replace(Arc::clone(&new_arc))
                            && let Ok(mut owned) = Arc::try_unwrap(old_session)
                        {
                            owned.shutdown().await;
                        }
                        app.backend_label = new_label;
                        app.clear_transcript();
                        let mode = new_arc.resumed_mode().unwrap_or("history replay");
                        replay_resumed_session(&mut app, &new_arc);
                        app.push_entry(
                            TranscriptKind::System,
                            format!("[session] switched to {} ({mode})", new_arc.session_id()),
                        );
                    }
                    Ok(SwitchOutcome::Compact(result)) => {
                        let new_arc = Arc::new(result.new_session);
                        if let Some(old_session) = session.replace(Arc::clone(&new_arc))
                            && let Ok(mut owned) = Arc::try_unwrap(old_session)
                        {
                            owned.shutdown().await;
                        }
                        app.clear_transcript();
                        app.push_entry(
                            TranscriptKind::System,
                            format!(
                                "[compact] Compacted {} turns via {} -> new session {}",
                                result.turn_count,
                                result.summarizer_label,
                                new_arc.session_id()
                            ),
                        );
                        app.push_entry(TranscriptKind::System, result.summary);
                    }
                    Err((prefix, err)) => {
                        if prefix == "[connect failed]" {
                            app.push_entry(
                                TranscriptKind::Error,
                                format!(
                                    "[connect failed] {err}\nTip: press Ctrl+P or run /backend to choose another backend, or /reconnect to retry."
                                ),
                            );
                        } else {
                            app.push_entry(TranscriptKind::Error, format!("{prefix}: {err}"));
                        }
                    }
                }
            }
            Some((kind, msg)) = local_rx.recv() => {
                app.push_entry(kind, msg);
            }
            Some(res) = workers_rx.recv() => {
                app.workers_refresh_in_flight = false;
                app.workers_last_refresh = Some(Instant::now());
                app.workers_snapshot = Some(res);
            }
            _ = tick.tick() => {
                if app.busy {
                    app.spinner_idx = app.spinner_idx.wrapping_add(1);
                }
                if app.workers_panel_open
                    && !app.workers_refresh_in_flight
                    && app
                        .workers_last_refresh
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
                {
                    trigger_workers_refresh(&mut app, &switcher, &workers_tx);
                }
            }
        }
    }

    if let Some(handle) = app.switch_task.take() {
        handle.abort();
    }
    if let Some(pending) = app.pending_permission.take() {
        respond_permission(pending, PermissionDecision::Reject);
    }
    drop(_terminal_guard);
    if let Some(sess) = session
        && let Ok(mut owned) = Arc::try_unwrap(sess)
    {
        owned.shutdown().await;
    }
    Ok(())
}

fn handle_mouse_event(mouse: MouseEvent, app: &mut TuiApp) {
    if app.pending_permission.is_some() {
        return;
    }
    if let Some(picker) = app.model_picker.as_mut() {
        match mouse.kind {
            MouseEventKind::ScrollUp => picker.move_model_up(),
            MouseEventKind::ScrollDown => picker.move_model_down(),
            _ => {}
        }
        return;
    }
    match mouse.kind {
        MouseEventKind::ScrollUp => app.scroll_up(3),
        MouseEventKind::ScrollDown => app.scroll_down(3),
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_key_event(
    key: KeyEvent,
    app: &mut TuiApp,
    session: Option<&Arc<AcpSession>>,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    prompt_tx: &mpsc::UnboundedSender<Result<String, String>>,
    local_tx: &mpsc::UnboundedSender<(TranscriptKind, String)>,
    switch_tx: &mpsc::UnboundedSender<SwitchResult>,
    workers_tx: &mpsc::UnboundedSender<Result<FleetListSnapshot, String>>,
) {
    if app.pending_permission.is_some() {
        handle_modal_key(key, app, session);
        return;
    }
    if app.model_picker.is_some() {
        handle_model_picker_key(key, app, session, switcher, guard, local_tx, switch_tx);
        return;
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let page_step = (app.last_viewport_height / 2).max(1);

    match key.code {
        KeyCode::Char('p') if ctrl => {
            if app.busy && (!app.switching || session.is_some()) {
                app.push_entry(
                    TranscriptKind::System,
                    "Cannot open model picker while busy.".to_string(),
                );
            } else {
                app.model_picker =
                    Some(ModelPicker::open(session.map(Arc::as_ref), switcher).await);
            }
        }
        KeyCode::Char('o') if ctrl => {
            export_transcript(app, session.map(Arc::as_ref), guard, None);
        }
        KeyCode::Tab => {
            let suggestions = compute_slash_suggestions(app, session.map(Arc::as_ref), switcher);
            if !suggestions.is_empty() {
                app.suggestion_idx = (app.suggestion_idx + 1) % suggestions.len();
            }
        }
        KeyCode::BackTab => {
            let suggestions = compute_slash_suggestions(app, session.map(Arc::as_ref), switcher);
            if !suggestions.is_empty() {
                app.suggestion_idx = if app.suggestion_idx == 0 {
                    suggestions.len() - 1
                } else {
                    app.suggestion_idx - 1
                };
            } else if let Some(sess) = session {
                // No suggestion list open: Shift+Tab cycles the permission mode.
                let next = read_permission_mode(Some(sess.as_ref())).cycle_next();
                write_permission_mode(sess, next).await;
                app.push_entry(
                    TranscriptKind::System,
                    format!("Permission mode updated to {}", permission_mode_label(next)),
                );
            }
        }
        KeyCode::Char('c') if ctrl => {
            if app.busy && !app.switching {
                if let Some(sess) = session {
                    let s = Arc::clone(sess);
                    tokio::spawn(async move {
                        let _ = s.cancel().await;
                    });
                    app.push_entry(
                        TranscriptKind::System,
                        "Cancelling active turn...".to_string(),
                    );
                }
            } else if app.switching {
                if let Some(handle) = app.switch_task.take() {
                    handle.abort();
                }
                let cancel_msg = match app.busy_activity.as_deref() {
                    Some(act) if act.starts_with("Connecting to ") => "[connect] cancelled.",
                    Some(act) if act.starts_with("Compacting") => "[compact] compaction cancelled.",
                    Some(act)
                        if act.starts_with("Starting new session")
                            || act.starts_with("Switching session") =>
                    {
                        "[session] cancelled."
                    }
                    _ => "[backend] switch cancelled.",
                };
                app.switching = false;
                app.busy = false;
                app.busy_since = None;
                app.busy_activity = None;
                app.push_entry(TranscriptKind::System, cancel_msg.to_string());
            } else {
                app.should_quit = true;
            }
        }
        KeyCode::Char('d') if ctrl => {
            if app.input.is_empty() {
                app.should_quit = true;
            } else {
                app.scroll_down(page_step);
            }
        }
        KeyCode::Char('u') if ctrl => {
            app.scroll_up(page_step);
        }
        KeyCode::PageUp => app.scroll_up(page_step),
        KeyCode::PageDown => app.scroll_down(page_step),
        KeyCode::Up if ctrl => app.scroll_up(3),
        KeyCode::Down if ctrl => app.scroll_down(3),
        KeyCode::Up if shift => app.scroll_up(1),
        KeyCode::Down if shift => app.scroll_down(1),
        KeyCode::Up => history_prev(app),
        KeyCode::Down => history_next(app),
        KeyCode::Left => {
            if app.cursor > 0 {
                app.cursor = prev_grapheme_boundary(&app.input, app.cursor);
            }
        }
        KeyCode::Right => {
            if app.cursor < app.input.len() {
                app.cursor = next_grapheme_boundary(&app.input, app.cursor);
            }
        }
        KeyCode::Home => app.cursor = 0,
        KeyCode::End => {
            if app.input.is_empty() || ctrl || (!app.follow_tail && app.cursor == app.input.len()) {
                app.jump_to_bottom();
            } else {
                app.cursor = app.input.len();
            }
        }
        KeyCode::Backspace => {
            if app.cursor > 0 {
                let prev = prev_grapheme_boundary(&app.input, app.cursor);
                app.input.drain(prev..app.cursor);
                app.cursor = prev;
                app.suggestion_idx = 0;
            }
        }
        KeyCode::Delete => {
            if app.cursor < app.input.len() {
                let next = next_grapheme_boundary(&app.input, app.cursor);
                app.input.drain(app.cursor..next);
                app.suggestion_idx = 0;
            }
        }
        KeyCode::Enter => {
            let submitted = std::mem::take(&mut app.input);
            app.cursor = 0;
            app.suggestion_idx = 0;
            app.history_idx = None;
            app.draft_input.clear();
            let trimmed = submitted.trim();
            if trimmed.is_empty() {
                return;
            }
            if app.history.last().is_none_or(|last| last != &submitted) {
                app.history.push(submitted.clone());
            }
            if trimmed.starts_with('/') {
                handle_slash_command(
                    trimmed, app, session, switcher, guard, local_tx, switch_tx, workers_tx,
                )
                .await;
            } else if let Some(sess) = session {
                if app.busy || app.switching {
                    app.push_entry(
                        TranscriptKind::System,
                        "Agent is busy; press Ctrl+C to cancel first.".to_string(),
                    );
                } else {
                    app.push_entry(TranscriptKind::User, submitted.clone());
                    app.jump_to_bottom();
                    app.busy = true;
                    app.busy_since = Some(Instant::now());
                    app.busy_activity = Some("Thinking".to_string());
                    app.spinner_idx = 0;
                    let s = Arc::clone(sess);
                    let tx = prompt_tx.clone();
                    tokio::spawn(async move {
                        let res = s.prompt(&submitted).await;
                        let mapped = match res {
                            Ok(_) => Ok(String::new()),
                            Err(err) => Err(err.to_string()),
                        };
                        let _ = tx.send(mapped);
                    });
                }
            } else {
                app.push_entry(TranscriptKind::System, NOT_CONNECTED_MSG.to_string());
            }
        }
        KeyCode::Char(' ') if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
            let suggestions = compute_slash_suggestions(app, session.map(Arc::as_ref), switcher);
            if !suggestions.is_empty() && app.cursor == app.input.len() {
                let idx = app.suggestion_idx.min(suggestions.len() - 1);
                let fill = &suggestions[idx].0;
                if app.input.trim_end() != fill.as_str() {
                    let append_space = matches!(
                        fill.as_str(),
                        "/model"
                            | "/reason"
                            | "/reasoning"
                            | "/effort"
                            | "/backend"
                            | "/subagent"
                            | "/mode"
                            | "/session"
                            | "/sessions"
                            | "/resume"
                            | "/compact"
                            | "/settings"
                            | "/role"
                            | "/config"
                            | "/settings compact-model"
                            | "/settings compact-reasoning"
                            | "/settings advisor-model"
                            | "/config compact-model"
                            | "/config compact-reasoning"
                            | "/config advisor-model"
                            | "/ls"
                            | "/read"
                            | "/shell"
                            | "/history"
                            | "/export"
                    );
                    app.input = if append_space {
                        format!("{fill} ")
                    } else {
                        fill.clone()
                    };
                    app.cursor = app.input.len();
                    app.suggestion_idx = 0;
                    app.history_idx = None;
                    return;
                }
            }
            app.input.insert(app.cursor, ' ');
            app.cursor += 1;
            app.suggestion_idx = 0;
        }
        KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
            app.input.insert(app.cursor, c);
            app.cursor += c.len_utf8();
            app.suggestion_idx = 0;
        }
        _ => {}
    }
}

fn handle_model_picker_key(
    key: KeyEvent,
    app: &mut TuiApp,
    session: Option<&Arc<AcpSession>>,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    local_tx: &mpsc::UnboundedSender<(TranscriptKind, String)>,
    switch_tx: &mpsc::UnboundedSender<SwitchResult>,
) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if key.code == KeyCode::Char('c') && ctrl {
        app.model_picker = None;
        if app.busy
            && !app.switching
            && let Some(sess) = session
        {
            let s = Arc::clone(sess);
            tokio::spawn(async move {
                let _ = s.cancel().await;
            });
        }
        return;
    }

    match key.code {
        KeyCode::Esc => {
            app.model_picker = None;
        }
        KeyCode::Left => {
            if let Some(picker) = app.model_picker.as_mut() {
                picker.move_reasoning_left();
            }
        }
        KeyCode::Right => {
            if let Some(picker) = app.model_picker.as_mut() {
                picker.move_reasoning_right();
            }
        }
        KeyCode::BackTab => {
            if let Some(picker) = app.model_picker.as_mut() {
                picker.switch_backend_prev();
            }
        }
        KeyCode::Tab => {
            if let Some(picker) = app.model_picker.as_mut() {
                picker.switch_backend_next();
            }
        }
        KeyCode::Up => {
            if let Some(picker) = app.model_picker.as_mut() {
                picker.move_model_up();
            }
        }
        KeyCode::Down => {
            if let Some(picker) = app.model_picker.as_mut() {
                picker.move_model_down();
            }
        }
        KeyCode::Enter => {
            let Some(picker) = app.model_picker.take() else {
                return;
            };
            let Some(backend) = picker.selected_backend() else {
                return;
            };
            let selected_model = picker.selected_model_id();
            let selected_reasoning = picker.selected_reasoning_id();
            let target_preset = backend.preset();
            let same_backend = session
                .map(|s| backends_equivalent(target_preset, s.backend_preset()))
                .unwrap_or(false);
            if same_backend {
                if let Some(sess) = session {
                    spawn_set_model_and_reasoning(
                        app,
                        sess,
                        local_tx,
                        selected_model,
                        selected_reasoning,
                    );
                }
            } else {
                trigger_backend_switch(
                    app,
                    session,
                    switcher,
                    guard,
                    switch_tx,
                    target_preset,
                    selected_model,
                    selected_reasoning,
                );
            }
        }
        _ => {}
    }
}

fn spawn_set_model_and_reasoning(
    app: &mut TuiApp,
    session: &Arc<AcpSession>,
    local_tx: &mpsc::UnboundedSender<(TranscriptKind, String)>,
    target_model: Option<String>,
    target_reasoning: Option<String>,
) {
    let s = Arc::clone(session);
    let tx = local_tx.clone();
    let mut notes = Vec::new();
    if let Some(m) = target_model.as_deref() {
        notes.push(format!("model: {m}"));
    }
    if let Some(r) = target_reasoning.as_deref() {
        notes.push(format!("reasoning: {r}"));
    }
    if !notes.is_empty() {
        app.push_entry(
            TranscriptKind::System,
            format!("[picker] applying {}...", notes.join(", ")),
        );
    }
    tokio::spawn(async move {
        let has_turns = s.has_prior_turns();
        let cur_model = {
            let models_lock = s.models();
            let guard = models_lock.read().await;
            guard.current_model.clone()
        };
        let mut changed = false;
        let mut model_changed = false;
        let mut reasoning_changed = false;

        if let Some(model_id) = target_model.as_deref()
            && cur_model.as_deref() != Some(model_id)
        {
            let is_model_change = setting_value_changed(cur_model.as_deref(), model_id);
            match s.set_model(model_id).await {
                Ok(active) => {
                    let shown = if active.is_empty() {
                        model_id.to_string()
                    } else {
                        active
                    };
                    let _ = tx.send((
                        TranscriptKind::System,
                        format!("[model] switched to {shown}"),
                    ));
                    changed = true;
                    model_changed = is_model_change;
                }
                Err(err) => {
                    let _ = tx.send((TranscriptKind::Error, format!("[model] {err}")));
                    return;
                }
            }
        }

        let (cur_reasoning, has_cfg, avail_reasoning) = {
            let models_lock = s.models();
            let guard = models_lock.read().await;
            (
                guard.current_reasoning.clone(),
                guard.has_config_options,
                guard.available_reasoning.clone(),
            )
        };

        if let Some(lvl) = target_reasoning.as_deref()
            && cur_reasoning.as_deref() != Some(lvl)
        {
            if has_cfg && avail_reasoning.is_empty() {
                let _ = tx.send((
                    TranscriptKind::System,
                    "[reasoning] current model does not expose reasoning levels; skipped"
                        .to_string(),
                ));
            } else {
                let is_reasoning_change = setting_value_changed(cur_reasoning.as_deref(), lvl);
                match s.set_reasoning(lvl).await {
                    Ok(resolved) => {
                        let shown = if resolved.is_empty() {
                            lvl.to_string()
                        } else {
                            resolved
                        };
                        let _ = tx.send((
                            TranscriptKind::System,
                            format!("[reasoning] set to {shown}"),
                        ));
                        changed = true;
                        reasoning_changed = is_reasoning_change;
                    }
                    Err(err) => {
                        let _ =
                            tx.send((TranscriptKind::Error, format!("[reasoning] failed: {err}")));
                        if let Some(notice) = cache_change_notice(has_turns, model_changed, false) {
                            let _ = tx.send((TranscriptKind::System, notice.to_string()));
                        }
                        return;
                    }
                }
            }
        }

        if let Some(notice) = cache_change_notice(has_turns, model_changed, reasoning_changed) {
            let _ = tx.send((TranscriptKind::System, notice.to_string()));
        }

        if !changed {
            let shown_model = target_model
                .or(cur_model)
                .unwrap_or_else(|| "default".to_string());
            let shown_reasoning = target_reasoning
                .or(cur_reasoning)
                .map(|r| format!(", reasoning: {r}"))
                .unwrap_or_default();
            let _ = tx.send((
                TranscriptKind::System,
                format!("[model] already using {shown_model}{shown_reasoning}"),
            ));
        }
    });
}

fn spawn_set_model(
    app: &mut TuiApp,
    session: &Arc<AcpSession>,
    local_tx: &mpsc::UnboundedSender<(TranscriptKind, String)>,
    target_id: String,
) {
    let s = Arc::clone(session);
    let tx = local_tx.clone();
    app.push_entry(
        TranscriptKind::System,
        format!("[model] switching to {target_id}..."),
    );
    tokio::spawn(async move {
        let cur_model = {
            let models_lock = s.models();
            let guard = models_lock.read().await;
            guard.current_model.clone()
        };
        let model_changed = setting_value_changed(cur_model.as_deref(), &target_id);
        let has_turns = s.has_prior_turns();
        match s.set_model(&target_id).await {
            Ok(active) => {
                let shown = if active.is_empty() { target_id } else { active };
                let _ = tx.send((
                    TranscriptKind::System,
                    format!("[model] switched to {shown}"),
                ));
                if let Some(notice) = cache_change_notice(has_turns, model_changed, false) {
                    let _ = tx.send((TranscriptKind::System, notice.to_string()));
                }
            }
            Err(err) => {
                let _ = tx.send((TranscriptKind::Error, format!("[model] {err}")));
            }
        }
    });
}

fn spawn_set_reasoning(
    _app: &mut TuiApp,
    session: &Arc<AcpSession>,
    local_tx: &mpsc::UnboundedSender<(TranscriptKind, String)>,
    target_level: String,
) {
    let s = Arc::clone(session);
    let tx = local_tx.clone();
    tokio::spawn(async move {
        let cur_reasoning = {
            let models_lock = s.models();
            let guard = models_lock.read().await;
            guard.current_reasoning.clone()
        };
        let reasoning_changed = setting_value_changed(cur_reasoning.as_deref(), &target_level);
        let has_turns = s.has_prior_turns();
        match s.set_reasoning(&target_level).await {
            Ok(resolved) => {
                let shown = if resolved.is_empty() {
                    target_level
                } else {
                    resolved
                };
                let _ = tx.send((
                    TranscriptKind::System,
                    format!("[reasoning] set to {shown}"),
                ));
                if let Some(notice) = cache_change_notice(has_turns, false, reasoning_changed) {
                    let _ = tx.send((TranscriptKind::System, notice.to_string()));
                }
            }
            Err(err) => {
                let _ = tx.send((TranscriptKind::Error, format!("[reasoning] failed: {err}")));
            }
        }
    });
}

async fn handle_reason_command(
    app: &mut TuiApp,
    session: Option<&Arc<AcpSession>>,
    local_tx: &mpsc::UnboundedSender<(TranscriptKind, String)>,
    rest: &str,
) {
    let Some(session) = session else {
        app.push_entry(TranscriptKind::System, NOT_CONNECTED_MSG.to_string());
        return;
    };
    if rest.is_empty() {
        let (current_model, current_reasoning, available_reasoning, has_config_options) = {
            let models_lock = session.models();
            let models = models_lock.read().await;
            (
                models.current_model.clone(),
                models.current_reasoning.clone(),
                models.available_reasoning.clone(),
                models.has_config_options,
            )
        };
        let shown_current = current_reasoning
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("none (default)");
        let levels = reasoning_levels_for_session(
            session.backend_preset(),
            current_model.as_deref(),
            &available_reasoning,
            has_config_options,
        );
        let mut lines = vec![format!("Current reasoning level: {shown_current}")];
        if levels.is_empty() {
            lines.push("This model does not expose configurable reasoning levels.".to_string());
        } else {
            if available_reasoning.is_empty() {
                lines.push("Available levels (backend catalog):".to_string());
            } else {
                lines.push("Available levels:".to_string());
            }
            for lvl in levels {
                let is_active = current_reasoning.as_deref() == Some(lvl.id.as_str());
                let marker = if is_active { " *" } else { "" };
                let detail = if lvl.name != lvl.id && !lvl.name.is_empty() {
                    format!(" — {}", lvl.name)
                } else if let Some(d) = lvl.description.as_deref().filter(|d| !d.is_empty()) {
                    format!(" — {d}")
                } else {
                    String::new()
                };
                lines.push(format!("  {}{}{}", lvl.id, detail, marker));
            }
        }
        lines.push("Usage: /reason <level> (aliases: /reasoning, /effort)".to_string());
        app.push_entry(TranscriptKind::System, lines.join("\n"));
        return;
    }

    spawn_set_reasoning(app, session, local_tx, rest.to_string());
}

#[allow(clippy::too_many_arguments)]
fn trigger_backend_switch(
    app: &mut TuiApp,
    session: Option<&Arc<AcpSession>>,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    switch_tx: &mpsc::UnboundedSender<SwitchResult>,
    target_backend: BackendPreset,
    target_model: Option<String>,
    target_reasoning: Option<String>,
) {
    if app.busy && !app.switching {
        app.push_entry(
            TranscriptKind::Error,
            "Cannot switch backend while busy; press Ctrl+C to cancel first.".to_string(),
        );
        return;
    }
    if app.switching {
        if session.is_none() {
            if let Some(handle) = app.switch_task.take() {
                handle.abort();
            }
            app.switching = false;
            app.busy = false;
            app.busy_since = None;
            app.busy_activity = None;
        } else {
            app.push_entry(
                TranscriptKind::Error,
                "Cannot switch backend while busy; press Ctrl+C to cancel first.".to_string(),
            );
            return;
        }
    }
    if target_backend == BackendPreset::Custom {
        app.push_entry(
            TranscriptKind::Error,
            "Cannot switch to custom backend interactively.".to_string(),
        );
        return;
    }

    let label = find_backend(&target_backend.to_string())
        .map(|b| b.id().to_string())
        .unwrap_or_else(|| target_backend.to_string());
    let perm = session
        .map(|s| read_permission_mode(Some(s.as_ref())))
        .unwrap_or(switcher.base_config.permission);
    let selection_note = match (target_model.as_deref(), target_reasoning.as_deref()) {
        (Some(m), Some(r)) => format!(" (model: {m}, reasoning: {r})"),
        (Some(m), None) => format!(" (model: {m})"),
        (None, Some(r)) => format!(" (reasoning: {r})"),
        (None, None) => String::new(),
    };
    app.push_entry(
        TranscriptKind::System,
        format!("[backend] switching to {label}{selection_note}..."),
    );
    app.busy = true;
    app.switching = true;
    app.busy_since = Some(Instant::now());
    app.busy_activity = Some(format!("Switching to {label}"));
    app.spinner_idx = 0;

    let sw = switcher.clone();
    let g = guard.clone();
    let tx = switch_tx.clone();
    app.switch_task = Some(tokio::spawn(async move {
        let res = sw
            .connect_backend_with_reasoning(
                &g,
                target_backend,
                target_model,
                target_reasoning,
                perm,
            )
            .await
            .map(|sess| SwitchOutcome::Backend {
                session: sess,
                label,
            })
            .map_err(|err| ("[backend] switch failed", format!("{err:#}")));
        let _ = tx.send(res);
    }));
}

fn handle_modal_key(key: KeyEvent, app: &mut TuiApp, session: Option<&Arc<AcpSession>>) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if key.code == KeyCode::Char('c') && ctrl {
        if let Some(pending) = app.pending_permission.take() {
            respond_permission(pending, PermissionDecision::Reject);
        }
        if app.busy {
            if let Some(sess) = session {
                let s = Arc::clone(sess);
                tokio::spawn(async move {
                    let _ = s.cancel().await;
                });
            }
        } else {
            app.should_quit = true;
        }
        return;
    }

    let Some(pending) = app.pending_permission.take() else {
        return;
    };

    match key.code {
        KeyCode::Char(c @ '1'..='9') => {
            let idx = (c as usize) - ('1' as usize);
            if let Some(opt) = pending.options.get(idx) {
                let id = opt.option_id.clone();
                let name = opt.name.clone();
                let decision = if opt.kind.eq_ignore_ascii_case("allow_always") {
                    PermissionDecision::AllowAlways(id)
                } else {
                    PermissionDecision::SelectOption(id)
                };
                respond_permission(pending, decision);
                app.push_entry(
                    TranscriptKind::System,
                    format!("Permission selected: {name}"),
                );
            } else {
                app.pending_permission = Some(pending);
            }
        }
        KeyCode::Char('y' | 'Y') => {
            if let Some(opt) = pending
                .options
                .iter()
                .find(|o| o.kind.eq_ignore_ascii_case("allow_once"))
            {
                let id = opt.option_id.clone();
                let name = opt.name.clone();
                respond_permission(pending, PermissionDecision::SelectOption(id));
                app.push_entry(
                    TranscriptKind::System,
                    format!("Permission selected: {name}"),
                );
            } else {
                app.pending_permission = Some(pending);
            }
        }
        KeyCode::Char('a' | 'A') => {
            if let Some(opt) = pending
                .options
                .iter()
                .find(|o| o.kind.eq_ignore_ascii_case("allow_always"))
            {
                let id = opt.option_id.clone();
                let name = opt.name.clone();
                respond_permission(pending, PermissionDecision::AllowAlways(id));
                app.push_entry(
                    TranscriptKind::System,
                    format!("Permission selected: {name}"),
                );
            } else {
                app.pending_permission = Some(pending);
            }
        }
        KeyCode::Char('n' | 'N') | KeyCode::Esc => {
            let title = pending.title.clone();
            respond_permission(pending, PermissionDecision::Reject);
            app.push_entry(
                TranscriptKind::System,
                format!("Permission rejected: {title}"),
            );
        }
        _ => {
            app.pending_permission = Some(pending);
        }
    }
}

async fn handle_reconnect_command(
    app: &mut TuiApp,
    session: Option<&Arc<AcpSession>>,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    switch_tx: &mpsc::UnboundedSender<SwitchResult>,
) {
    if app.busy && !app.switching {
        app.push_entry(
            TranscriptKind::Error,
            "Cannot reconnect while busy; press Ctrl+C to cancel first.".to_string(),
        );
        return;
    }
    if app.switching {
        app.push_entry(
            TranscriptKind::System,
            "[connect] already connecting; press Ctrl+C to cancel first.".to_string(),
        );
        return;
    }

    let Some(sess) = session else {
        spawn_initial_connect(app, switcher, guard, switch_tx);
        return;
    };

    let active_backend = sess.backend();
    let (active_model, active_reasoning) = {
        let models_lock = sess.models();
        let models = models_lock.read().await;
        (
            models
                .current_model
                .clone()
                .filter(|s| !s.trim().is_empty()),
            models
                .current_reasoning
                .clone()
                .filter(|s| !s.trim().is_empty()),
        )
    };
    let perm = read_permission_mode(Some(sess.as_ref()));
    let label = app.backend_label.clone();

    app.push_entry(
        TranscriptKind::System,
        format!(
            "[connect] Reconnecting to {label}... (ACP startup logs will stream below; Ctrl+C to cancel)"
        ),
    );
    app.busy = true;
    app.switching = true;
    app.busy_since = Some(Instant::now());
    app.busy_activity = Some(format!("Connecting to {label}"));
    app.spinner_idx = 0;

    let sw = switcher.clone();
    let g = guard.clone();
    let tx = switch_tx.clone();
    app.switch_task = Some(tokio::spawn(async move {
        let res = sw
            .connect_session(
                &g,
                active_backend,
                active_model,
                active_reasoning,
                perm,
                None,
                sw.base_config.persist_history,
                sw.base_config.disable_mcp,
            )
            .await
            .map(SwitchOutcome::InitialConnect)
            .map_err(|err| ("[connect failed]", format!("{err:#}")));
        let _ = tx.send(res);
    }));
}

#[allow(clippy::too_many_arguments)]
async fn handle_slash_command(
    cmdline: &str,
    app: &mut TuiApp,
    session: Option<&Arc<AcpSession>>,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    local_tx: &mpsc::UnboundedSender<(TranscriptKind, String)>,
    switch_tx: &mpsc::UnboundedSender<SwitchResult>,
    workers_tx: &mpsc::UnboundedSender<Result<FleetListSnapshot, String>>,
) {
    let mut parts = cmdline.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();

    match cmd {
        "/help" => {
            app.push_entry(
                TranscriptKind::System,
                [
                    "Slash commands:",
                    "  /help                         Show this help",
                    "  /ls [path]                    List workspace files locally",
                    "  /read <path> [offset] [limit] Read file locally",
                    "  /shell <cmd>                  Run shell command locally",
                    "  /backend [name] [--model M]   Open picker or live-switch backend",
                    "  /model [id|backend/model]     Open picker or switch model/backend",
                    "  /reconnect                    Retry or reconnect the ACP session",
                    "  /reason [level]               Show or change reasoning/effort level",
                    "  /subagent <backend> [--model M] <prompt> Run a one-shot subagent",
                    "  /workers [on|off|refresh]     Toggle live connected workers side panel",
                    "  /mode <auto-read|plan|ask|auto-all> Change permission mode live",
                    "  /session [new|list|<#|id>]    List, start new, or switch saved sessions",
                    "  /compact [focus...]           Summarize conversation into a fresh session",
                    "                                (summarizer: settings compact_model/compact_backend/compact_reasoning, e.g. `/settings compact-model claude/haiku` for a cheap model; timeout: compact_timeout_secs, default 120)",
                    "  /settings [show|compact-model|compact-reasoning|reset] View/edit settings",
                    "  /thoughts                     Toggle thought output",
                    "  /history [limit]              List saved conversation sessions",
                    "  /export [path]                Save full transcript to file (or Ctrl+O)",
                    "  /pager                        View full transcript in $PAGER (less -R)",
                    "  /mouse                        Toggle mouse capture (wheel scroll vs drag-select)",
                    "  /status                       Show session & workspace status",
                    "  /stats, /usage                Show token usage & prompt-cache hit rate",
                    "  /clear                        Clear transcript",
                    "  /exit, /quit                  Exit TUI",
                    "Keys: Enter send | Ctrl+P picker | Ctrl+O export | PgUp/PgDn/Ctrl+↑↓/Wheel scroll | End bottom | Ctrl+C cancel/quit",
                ]
                .join("\n"),
            );
        }
        "/ls" => {
            let path = if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            };
            match run_ls(
                guard,
                LsArgs {
                    path,
                    ..Default::default()
                },
            ) {
                Ok(out) => app.push_entry(TranscriptKind::Tool, format!("[local ls]\n{out}")),
                Err(err) => app.push_entry(TranscriptKind::Error, format!("[local ls] {err}")),
            }
        }
        "/read" => {
            let args: Vec<&str> = rest.split_whitespace().collect();
            if args.is_empty() {
                app.push_entry(
                    TranscriptKind::Error,
                    "Usage: /read <path> [offset] [limit]".to_string(),
                );
                return;
            }
            let path = args[0].to_string();
            let offset = match args.get(1) {
                Some(s) => match s.parse::<usize>() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        app.push_entry(TranscriptKind::Error, format!("Invalid offset: {s}"));
                        return;
                    }
                },
                None => None,
            };
            let limit = match args.get(2) {
                Some(s) => match s.parse::<usize>() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        app.push_entry(TranscriptKind::Error, format!("Invalid limit: {s}"));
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
                    max_line_chars: None,
                },
            ) {
                Ok(out) => app.push_entry(TranscriptKind::Tool, format!("[local read]\n{out}")),
                Err(err) => app.push_entry(TranscriptKind::Error, format!("[local read] {err}")),
            }
        }
        "/shell" => {
            if rest.is_empty() {
                app.push_entry(TranscriptKind::Error, "Usage: /shell <cmd>".to_string());
                return;
            }
            let command = rest.to_string();
            let guard_cloned = guard.clone();
            let tx = local_tx.clone();
            app.push_entry(
                TranscriptKind::System,
                format!("[local shell] running: {command}"),
            );
            tokio::spawn(async move {
                match run_shell(
                    &guard_cloned,
                    ShellArgs {
                        command,
                        cwd: None,
                        timeout_ms: None,
                        max_output: None,
                        sandbox: None,
                    },
                )
                .await
                {
                    Ok(out) => {
                        let _ = tx.send((TranscriptKind::Tool, format!("[local shell]\n{out}")));
                    }
                    Err(err) => {
                        let _ = tx.send((TranscriptKind::Error, format!("[local shell] {err}")));
                    }
                }
            });
        }
        "/backend" => {
            if rest.is_empty() {
                if app.busy && (!app.switching || session.is_some()) {
                    app.push_entry(
                        TranscriptKind::System,
                        "Cannot open backend/model picker while busy.".to_string(),
                    );
                } else {
                    app.model_picker =
                        Some(ModelPicker::open(session.map(Arc::as_ref), switcher).await);
                }
            } else {
                match parse_backend_switch_args(rest) {
                    Ok((target_preset, model)) => {
                        trigger_backend_switch(
                            app,
                            session,
                            switcher,
                            guard,
                            switch_tx,
                            target_preset,
                            model,
                            None,
                        );
                    }
                    Err(err) => {
                        app.push_entry(TranscriptKind::Error, format!("[backend] {err}"));
                    }
                }
            }
        }
        "/model" => {
            if rest.is_empty() {
                if app.busy && (!app.switching || session.is_some()) {
                    app.push_entry(
                        TranscriptKind::System,
                        "Cannot open backend/model picker while busy.".to_string(),
                    );
                } else {
                    app.model_picker =
                        Some(ModelPicker::open(session.map(Arc::as_ref), switcher).await);
                }
            } else if let Some(sess) = session {
                let cur_preset = sess.backend_preset();
                let live_models = sess.models().read().await.available.clone();
                if let Ok(idx) = rest.parse::<usize>() {
                    let merged = merge_models(live_models, cur_preset);
                    if idx >= 1 && idx <= merged.len() {
                        spawn_set_model(app, sess, local_tx, merged[idx - 1].id.clone());
                    } else {
                        app.push_entry(
                            TranscriptKind::Error,
                            format!("[model] invalid model number: {idx} (1..={})", merged.len()),
                        );
                    }
                } else {
                    match resolve_model_target_by_name(rest, cur_preset, &live_models) {
                        Ok((Some(target_backend), model_id)) => {
                            trigger_backend_switch(
                                app,
                                session,
                                switcher,
                                guard,
                                switch_tx,
                                target_backend,
                                Some(model_id),
                                None,
                            );
                        }
                        Ok((None, model_id)) => {
                            spawn_set_model(app, sess, local_tx, model_id);
                        }
                        Err(err) => {
                            app.push_entry(TranscriptKind::Error, format!("[model] {err}"));
                        }
                    }
                }
            } else {
                let cur_preset = switcher.base_config.backend;
                let live_models = Vec::new();
                if let Ok(idx) = rest.parse::<usize>() {
                    let merged = merge_models(live_models, cur_preset);
                    if idx >= 1 && idx <= merged.len() {
                        trigger_backend_switch(
                            app,
                            session,
                            switcher,
                            guard,
                            switch_tx,
                            cur_preset,
                            Some(merged[idx - 1].id.clone()),
                            None,
                        );
                    } else {
                        app.push_entry(
                            TranscriptKind::Error,
                            format!("[model] invalid model number: {idx} (1..={})", merged.len()),
                        );
                    }
                } else {
                    match resolve_model_target_by_name(rest, cur_preset, &live_models) {
                        Ok((target_backend, model_id)) => {
                            trigger_backend_switch(
                                app,
                                session,
                                switcher,
                                guard,
                                switch_tx,
                                target_backend.unwrap_or(cur_preset),
                                Some(model_id),
                                None,
                            );
                        }
                        Err(err) => {
                            app.push_entry(TranscriptKind::Error, format!("[model] {err}"));
                        }
                    }
                }
            }
        }
        "/reconnect" => {
            handle_reconnect_command(app, session, switcher, guard, switch_tx).await;
        }
        "/reason" | "/reasoning" | "/effort" => {
            handle_reason_command(app, session, local_tx, rest).await;
        }
        "/subagent" => {
            let (backend, model, prompt) = match parse_subagent_command(rest) {
                Ok(parsed) => parsed,
                Err(usage) => {
                    app.push_entry(TranscriptKind::Error, usage.to_string());
                    return;
                }
            };
            let guard_cloned = guard.clone();
            let tx = local_tx.clone();
            let model_note = model
                .as_deref()
                .map(|m| format!(" (model: {m})"))
                .unwrap_or_default();
            app.push_entry(
                TranscriptKind::System,
                format!("[subagent:{backend}{model_note}] running..."),
            );
            tokio::spawn(async move {
                let args = SubagentArgs {
                    backend: Some(backend.clone()),
                    prompt,
                    model,
                    cwd: None,
                    permission: None,
                    timeout_ms: None,
                    allow_agent_tools: None,
                    cmd: None,
                    action: None,
                    resume_session: None,
                    background: None,
                    job_id: None,
                    dry_run: None,
                    reasoning: None,
                    worker: None,
                    ..Default::default()
                };
                match run_subagent(&guard_cloned, args).await {
                    Ok(out) => {
                        let _ =
                            tx.send((TranscriptKind::Tool, format!("[subagent:{backend}]\n{out}")));
                    }
                    Err(err) => {
                        let _ =
                            tx.send((TranscriptKind::Error, format!("[subagent:{backend}] {err}")));
                    }
                }
            });
        }
        "/mode" => {
            let Some(sess) = session else {
                app.push_entry(TranscriptKind::System, NOT_CONNECTED_MSG.to_string());
                return;
            };
            let Some(new_mode) = PermissionMode::parse(rest) else {
                app.push_entry(
                    TranscriptKind::Error,
                    "Usage: /mode <auto-read|plan|ask|auto-all>".to_string(),
                );
                return;
            };
            write_permission_mode(sess, new_mode).await;
            app.push_entry(
                TranscriptKind::System,
                format!(
                    "Permission mode updated to {}",
                    permission_mode_label(new_mode)
                ),
            );
        }
        "/thoughts" => {
            app.show_thoughts = !app.show_thoughts;
            app.push_entry(
                TranscriptKind::System,
                format!(
                    "Thoughts display: {}",
                    if app.show_thoughts { "ON" } else { "OFF" }
                ),
            );
        }
        "/history" => {
            handle_history_command(app, session.map(Arc::as_ref), rest);
        }
        "/session" | "/sessions" | "/resume" => {
            handle_session_command(app, session, switcher, guard, switch_tx, rest).await;
        }
        "/compact" => {
            handle_compact_command(app, session, switcher, guard, switch_tx, rest).await;
        }
        "/settings" | "/config" => {
            handle_settings_command(app, rest);
        }
        "/role" => {
            handle_settings_command(app, &format!("role {rest}"));
        }
        "/export" => {
            let path_arg = if rest.is_empty() { None } else { Some(rest) };
            export_transcript(app, session.map(Arc::as_ref), guard, path_arg);
        }
        "/pager" => {
            app.pending_pager = true;
        }
        "/mouse" => {
            app.mouse_capture = !app.mouse_capture;
            let res = if app.mouse_capture {
                execute!(io::stdout(), EnableMouseCapture)
            } else {
                execute!(io::stdout(), DisableMouseCapture)
            };
            match res {
                Ok(()) => {
                    let note = if app.mouse_capture {
                        "Mouse capture: ON (wheel scroll enabled; hold Shift to drag-select)"
                    } else {
                        "Mouse capture: OFF (raw terminal drag-to-copy enabled)"
                    };
                    app.push_entry(TranscriptKind::System, note.to_string());
                }
                Err(err) => {
                    app.mouse_capture = !app.mouse_capture;
                    app.push_entry(
                        TranscriptKind::Error,
                        format!("[mouse] failed to toggle mouse capture: {err}"),
                    );
                }
            }
        }
        "/status" => {
            let Some(sess) = session else {
                app.push_entry(TranscriptKind::System, NOT_CONNECTED_MSG.to_string());
                return;
            };
            let mode = permission_mode_label(read_permission_mode(Some(sess.as_ref())));
            let tools_policy = if sess.allow_agent_tools() {
                "ALLOWED"
            } else {
                "BLOCKED"
            };
            let remote = app.remote_addr.as_deref().unwrap_or("local");
            let models_lock = sess.models();
            let models_guard = models_lock.read().await;
            let current_model = models_guard
                .current_model
                .as_deref()
                .unwrap_or("default")
                .to_string();
            let reasoning_note = models_guard
                .current_reasoning
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|r| format!(" [{r}]"))
                .unwrap_or_default();
            let available_models = models_guard.available.len();
            drop(models_guard);
            app.push_entry(
                TranscriptKind::System,
                format!(
                    "backend={} | connection={} | workspace={} | agent={} | model={}{} ({} available) | session={} | mode={} | built-in tools={} | thoughts={}",
                    app.backend_label,
                    remote,
                    guard.root().display(),
                    sess.agent_name(),
                    current_model,
                    reasoning_note,
                    available_models,
                    sess.session_id(),
                    mode,
                    tools_policy,
                    if app.show_thoughts { "on" } else { "off" },
                ),
            );
        }
        "/stats" | "/usage" => {
            let Some(sess) = session else {
                app.push_entry(TranscriptKind::System, "No active session.".to_string());
                return;
            };
            let report = sess.usage_stats().report_lines();
            let mut lines = Vec::with_capacity(1 + report.len());
            lines.push("Token usage (this session):".to_string());
            for line in report {
                lines.push(format!("  {line}"));
            }
            app.push_entry(TranscriptKind::System, lines.join("\n"));
        }
        "/workers" | "/fleet" => match rest.to_ascii_lowercase().as_str() {
            "" => {
                app.workers_panel_open = !app.workers_panel_open;
                if app.workers_panel_open {
                    trigger_workers_refresh(app, switcher, workers_tx);
                }
            }
            "on" | "open" => {
                app.workers_panel_open = true;
                trigger_workers_refresh(app, switcher, workers_tx);
            }
            "off" | "close" => {
                app.workers_panel_open = false;
            }
            "refresh" => {
                app.workers_panel_open = true;
                trigger_workers_refresh(app, switcher, workers_tx);
            }
            _ => {
                app.push_entry(
                    TranscriptKind::Error,
                    "Usage: /workers [on|off|open|close|refresh]".to_string(),
                );
            }
        },
        "/clear" => {
            app.clear_transcript();
        }
        "/exit" | "/quit" => {
            app.should_quit = true;
        }
        _ => {
            app.push_entry(
                TranscriptKind::Error,
                format!("Unknown command: {cmd}. Try /help."),
            );
        }
    }
    app.jump_to_bottom();
}

fn resolve_ui_fleet_target(switcher: &SessionSwitcher) -> FleetClientTarget {
    resolve_fleet_client_target(
        switcher.remote_addr.as_deref(),
        switcher.remote_token.as_deref(),
        switcher.remote_tls.clone(),
    )
}

fn trigger_workers_refresh(
    app: &mut TuiApp,
    switcher: &SessionSwitcher,
    workers_tx: &mpsc::UnboundedSender<Result<FleetListSnapshot, String>>,
) {
    if app.workers_refresh_in_flight {
        return;
    }
    let target = resolve_ui_fleet_target(switcher);
    app.workers_refresh_in_flight = true;
    app.workers_server_label = target.server.clone();
    let tx = workers_tx.clone();
    tokio::spawn(async move {
        let res = fetch_fleet_list(&target, None)
            .await
            .map_err(|e| format!("{e:#}"));
        let _ = tx.send(res);
    });
}

fn truncate_worker_cwd(cwd: &str, max_chars: usize) -> String {
    let count = cwd.chars().count();
    if count <= max_chars {
        return cwd.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let keep = max_chars - 1;
    let tail: String = cwd
        .chars()
        .rev()
        .take(keep)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

fn render_permission_modal(frame: &mut ratatui::Frame<'_>, area: Rect, perm: &PendingPermission) {
    let width = ((area.width as u32 * 75) / 100)
        .clamp(40, 84)
        .min(area.width as u32) as u16;
    let height = (10 + perm.options.len() as u16)
        .min(area.height.saturating_sub(2))
        .max(8);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let popup = Rect::new(x, y, width, height);

    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(Span::styled(
            perm.title.clone(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];

    let inner_w = width.saturating_sub(4).max(1) as usize;
    for raw in perm.summary.lines() {
        wrap_single_line(
            "",
            Style::default(),
            raw,
            Style::default(),
            inner_w,
            &mut lines,
        );
    }
    lines.push(Line::from(""));

    for (i, opt) in perm.options.iter().enumerate() {
        lines.push(Line::from(vec![
            Span::styled(
                format!("[{}] ", i + 1),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("{} ({})", opt.name, opt.kind)),
        ]));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Keys: [1-9] select | [y] allow once | [a] allow always | [n/Esc] reject",
        Style::default().fg(Color::DarkGray),
    )));

    let modal = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Permission Required ")
            .border_style(Style::default().fg(Color::Yellow)),
    );
    frame.render_widget(modal, popup);
}

fn render_model_picker(frame: &mut ratatui::Frame<'_>, area: Rect, picker: &ModelPicker) {
    let width = ((area.width as u32 * 74) / 100)
        .max(44.min(area.width as u32))
        .min(area.width as u32) as u16;
    let height = ((area.height as u32 * 64) / 100)
        .max(15.min(area.height as u32))
        .min(area.height as u32) as u16;
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let popup = Rect::new(x, y, width, height);

    frame.render_widget(Clear, popup);

    let outer = Block::default()
        .borders(Borders::ALL)
        .title(" Backend, Model & Reasoning Picker ")
        .border_style(Style::default().fg(Color::Cyan));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    if inner.height < 5 || inner.width < 10 {
        return;
    }

    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(inner);

    let h_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
        .split(v_chunks[0]);

    let backend_lines: Vec<Line<'static>> = picker
        .backends
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let is_sel = i == picker.backend_idx;
            let is_active = backends_equivalent(b.preset(), picker.active_backend);
            let prefix = if is_sel { "▸ " } else { "  " };
            let style = if is_sel {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let mut spans = vec![Span::styled(format!("{prefix}{}", b.id()), style)];
            if is_active {
                spans.push(Span::styled(
                    " *",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            Line::from(spans)
        })
        .collect();

    let backends_widget = Paragraph::new(backend_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Backends ")
            .border_style(Style::default().fg(Color::Blue)),
    );
    frame.render_widget(backends_widget, h_chunks[0]);

    let selected_backend = picker.selected_backend();
    let backend_name = selected_backend.map(|b| b.id()).unwrap_or("none");
    let models = picker.models_for_selected_backend();
    let is_current_backend =
        selected_backend.is_some_and(|b| backends_equivalent(b.preset(), picker.active_backend));

    let model_lines: Vec<Line<'static>> = if models.is_empty() {
        vec![Line::from(Span::styled(
            "  (no models listed)",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        models
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let is_sel = i == picker.model_idx;
                let is_active =
                    is_current_backend && picker.active_model.as_deref() == Some(m.id.as_str());
                let prefix = if is_sel { "▸ " } else { "  " };
                let id_style = if is_sel {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                let mut spans = vec![Span::styled(format!("{prefix}{}", m.id), id_style)];
                if !m.name.is_empty() && m.name != m.id {
                    let name_style = if is_sel {
                        id_style
                    } else {
                        Style::default().fg(Color::Gray)
                    };
                    spans.push(Span::styled(format!(" — {}", m.name), name_style));
                }
                if is_active {
                    spans.push(Span::styled(
                        " *",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                if let Some(desc) = m.description.as_deref().filter(|d| !d.is_empty()) {
                    spans.push(Span::styled(
                        format!(" ({desc})"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                Line::from(spans)
            })
            .collect()
    };

    let pane_height = h_chunks[1].height.saturating_sub(2).max(1) as usize;
    let model_scroll = if picker.model_idx >= pane_height {
        picker.model_idx + 1 - pane_height
    } else {
        0
    };
    let models_widget = Paragraph::new(model_lines)
        .scroll((model_scroll.min(u16::MAX as usize) as u16, 0))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Models for {backend_name} "))
                .border_style(Style::default().fg(Color::Blue)),
        );
    frame.render_widget(models_widget, h_chunks[1]);

    let reasoning_levels = picker.reasoning_levels_for_selection();
    let selected_model_id = picker.selected_model_id();
    let is_active_model =
        is_current_backend && picker.active_model.as_deref() == selected_model_id.as_deref();
    let reasoning_line = if reasoning_levels.is_empty() {
        Line::from(Span::styled(
            "  (not supported by this model)",
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        let mut spans = vec![Span::styled("  ◀  ", Style::default().fg(Color::DarkGray))];
        for (i, lvl) in reasoning_levels.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw("  "));
            }
            let is_sel = i == picker.reasoning_idx;
            let is_active = is_active_model
                && picker
                    .active_reasoning
                    .as_deref()
                    .is_some_and(|cur| cur.eq_ignore_ascii_case(&lvl.id));
            if is_sel {
                let star = if is_active { "*" } else { "" };
                spans.push(Span::styled(
                    format!("[ {}{} ]", lvl.id, star),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::styled(
                    format!(" {} ", lvl.id),
                    Style::default().fg(Color::White),
                ));
                if is_active {
                    spans.push(Span::styled(
                        "*",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
            }
        }
        spans.push(Span::styled("  ▶", Style::default().fg(Color::DarkGray)));
        Line::from(spans)
    };
    let reasoning_widget = Paragraph::new(reasoning_line).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Reasoning (←/→) ")
            .border_style(Style::default().fg(Color::Yellow)),
    );
    frame.render_widget(reasoning_widget, v_chunks[1]);

    let footer = Paragraph::new(Line::from(Span::styled(
        "←/→: reasoning | ↑/↓: model | Tab/Shift+Tab: backend | Enter: apply | Esc: cancel",
        Style::default().fg(Color::DarkGray),
    )));
    frame.render_widget(footer, v_chunks[2]);
}

fn compute_slash_suggestions(
    app: &TuiApp,
    session: Option<&AcpSession>,
    switcher: &SessionSwitcher,
) -> Vec<(String, String)> {
    const MAX_SUGGESTIONS: usize = 12;
    let trimmed = app.input.trim_start();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if !trimmed.starts_with('/') {
        return out;
    }

    // Top-level slash command suggestions when no space has been typed yet.
    if !trimmed.chars().any(char::is_whitespace) {
        const COMMANDS: &[(&str, &str)] = &[
            ("/model", "Open model picker or switch model"),
            (
                "/reason",
                "Show or change reasoning/effort level (Tab+Space)",
            ),
            ("/backend", "Open backend picker or switch backend"),
            ("/reconnect", "Reconnect or retry ACP session"),
            ("/subagent", "Delegate task to another ACP backend"),
            ("/workers", "Toggle live connected workers side panel"),
            (
                "/mode",
                "Change permission mode (auto-read|plan|ask|auto-all)",
            ),
            ("/session", "List, start new, or switch saved sessions"),
            ("/compact", "Summarize conversation into a fresh session"),
            ("/settings", "View or update compact model & settings"),
            (
                "/role",
                "Set subagent role model: /role <role> <backend> <model> [reasoning]",
            ),
            ("/history", "List saved conversation sessions"),
            ("/export", "Export full transcript to a file (Ctrl+O)"),
            ("/pager", "Open full transcript in $PAGER"),
            ("/mouse", "Toggle mouse wheel capture vs raw drag-select"),
            ("/ls", "List workspace files locally"),
            ("/read", "Read a workspace file locally"),
            ("/shell", "Run a local shell command"),
            ("/thoughts", "Toggle thought output"),
            ("/status", "Show session, model & workspace status"),
            ("/stats", "Show token usage & prompt-cache hit rate"),
            ("/clear", "Clear transcript"),
            ("/help", "Show help"),
            ("/exit", "Exit TUI"),
        ];
        let lower = trimmed.to_ascii_lowercase();
        for (cmd, desc) in COMMANDS {
            if cmd.starts_with(&lower) {
                out.push(((*cmd).to_string(), (*desc).to_string()));
                if out.len() >= MAX_SUGGESTIONS {
                    break;
                }
            }
        }
        return out;
    }

    for cmd in ["/reasoning", "/effort", "/reason"] {
        if let Some(rest) = trimmed.strip_prefix(cmd)
            && rest.starts_with(char::is_whitespace)
        {
            let query = rest.trim_start().to_ascii_lowercase();
            let (preset, current_model, current_reasoning, available_reasoning, has_config_options) =
                match session {
                    Some(s) => {
                        let models = s.models();
                        let (cm, cr, ar, hco) = models
                            .try_read()
                            .map(|g| {
                                (
                                    g.current_model.clone(),
                                    g.current_reasoning.clone(),
                                    g.available_reasoning.clone(),
                                    g.has_config_options,
                                )
                            })
                            .unwrap_or_default();
                        (s.backend_preset(), cm, cr, ar, hco)
                    }
                    None => (
                        switcher.base_config.backend,
                        switcher.base_config.model.clone(),
                        switcher.base_config.reasoning.clone(),
                        Vec::new(),
                        false,
                    ),
                };
            for lvl in reasoning_levels_for_session(
                preset,
                current_model.as_deref(),
                &available_reasoning,
                has_config_options,
            ) {
                if query.is_empty()
                    || lvl.id.to_ascii_lowercase().contains(&query)
                    || lvl.name.to_ascii_lowercase().contains(&query)
                {
                    let fill = format!("{cmd} {}", lvl.id);
                    if seen.insert(fill.clone()) {
                        let is_active = current_reasoning.as_deref() == Some(lvl.id.as_str());
                        out.push((fill, format_reasoning_desc(&lvl, is_active)));
                    }
                    if out.len() >= MAX_SUGGESTIONS {
                        return out;
                    }
                }
            }
            return out;
        }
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
            if prefix.is_empty() || m.starts_with(&prefix) {
                out.push((format!("/mode {m}"), desc.to_string()));
            }
        }
        return out;
    }

    for cmd in ["/workers", "/fleet"] {
        if let Some(rest) = trimmed.strip_prefix(cmd)
            && rest.starts_with(char::is_whitespace)
        {
            let prefix = rest.trim_start().to_ascii_lowercase();
            for (sub, desc) in [
                ("on", "Open the connected workers side panel"),
                ("off", "Close the connected workers side panel"),
                ("refresh", "Open if closed and refresh worker list"),
            ] {
                if prefix.is_empty() || sub.starts_with(&prefix) {
                    out.push((format!("{cmd} {sub}"), desc.to_string()));
                }
            }
            return out;
        }
    }

    for cmd in ["/sessions", "/session", "/resume"] {
        if let Some(rest) = trimmed.strip_prefix(cmd)
            && rest.starts_with(char::is_whitespace)
        {
            let query = rest.trim_start().to_ascii_lowercase();
            if query.is_empty() || "new".starts_with(&query) {
                let fill = format!("{cmd} new");
                if seen.insert(fill.clone()) {
                    out.push((fill, "Start a fresh session".to_string()));
                }
            }
            if query.is_empty() || "list".starts_with(&query) {
                let fill = format!("{cmd} list");
                if seen.insert(fill.clone()) {
                    out.push((fill, "List saved sessions".to_string()));
                }
            }
            if let Some(sess) = session
                && let Ok(sessions) = sess.history_store().list_sessions(None, 10)
            {
                let active_sid = sess.session_id();
                for (idx, s) in sessions.iter().enumerate() {
                    let index_str = (idx + 1).to_string();
                    let sid_lower = s.session_id.to_ascii_lowercase();
                    let preview_lower = s.preview.to_ascii_lowercase();
                    if query.is_empty()
                        || index_str == query
                        || sid_lower.contains(&query)
                        || preview_lower.contains(&query)
                    {
                        let fill = format!("{cmd} {}", s.session_id);
                        if seen.insert(fill.clone()) {
                            let marker = if s.session_id == active_sid { " *" } else { "" };
                            let preview = compact_preview(&s.preview, 32);
                            out.push((
                                fill,
                                format!(
                                    "#{} {} | {} turns | {}{}",
                                    idx + 1,
                                    s.backend,
                                    s.turn_count,
                                    preview,
                                    marker
                                ),
                            ));
                        }
                        if out.len() >= MAX_SUGGESTIONS {
                            return out;
                        }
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
                if let Some(sub_rest) = after_cmd.strip_prefix(sub)
                    && sub_rest.starts_with(char::is_whitespace)
                {
                    let query = sub_rest.trim_start();
                    let query_lower = query.to_ascii_lowercase();
                    let prefix = format!("{cmd} {sub}");
                    if query_lower.is_empty() || "default".starts_with(&query_lower) {
                        let fill = format!("{prefix} default");
                        if seen.insert(fill.clone()) {
                            out.push((fill, default_desc.to_string()));
                        }
                    }
                    push_model_suggestions(
                        session,
                        switcher,
                        &prefix,
                        &query_lower,
                        MAX_SUGGESTIONS,
                        &mut seen,
                        &mut out,
                    );
                    return out;
                }
            }

            if let Some(sub_rest) = after_cmd.strip_prefix("compact-reasoning")
                && sub_rest.starts_with(char::is_whitespace)
            {
                let query = sub_rest.trim_start().to_ascii_lowercase();
                if query.is_empty() || "default".starts_with(&query) {
                    let fill = format!("{cmd} compact-reasoning default");
                    if seen.insert(fill.clone()) {
                        out.push((fill, "Use active session reasoning".to_string()));
                    }
                }
                let settings = load_settings();
                let (active_preset, active_model, available_reasoning, has_config_options) =
                    match session {
                        Some(s) => {
                            let models = s.models();
                            let (cm, ar, hco) = models
                                .try_read()
                                .map(|g| {
                                    (
                                        g.current_model.clone(),
                                        g.available_reasoning.clone(),
                                        g.has_config_options,
                                    )
                                })
                                .unwrap_or_default();
                            (s.backend_preset(), cm, ar, hco)
                        }
                        None => (
                            switcher.base_config.backend,
                            switcher.base_config.model.clone(),
                            Vec::new(),
                            false,
                        ),
                    };
                for lvl in compact_reasoning_levels(
                    &settings,
                    active_preset,
                    active_model.as_deref(),
                    &available_reasoning,
                    has_config_options,
                ) {
                    if query.is_empty()
                        || lvl.id.to_ascii_lowercase().contains(&query)
                        || lvl.name.to_ascii_lowercase().contains(&query)
                    {
                        let fill = format!("{cmd} compact-reasoning {}", lvl.id);
                        if seen.insert(fill.clone()) {
                            out.push((fill, format_reasoning_desc(&lvl, false)));
                        }
                        if out.len() >= MAX_SUGGESTIONS {
                            return out;
                        }
                    }
                }
                return out;
            }

            let query = after_cmd.to_ascii_lowercase();
            for (sub, desc) in [
                ("show", "Show current settings and config file path"),
                (
                    "compact-model",
                    "Set model for /compact (<model|backend/model|default>)",
                ),
                (
                    "compact-reasoning",
                    "Set reasoning level for /compact (<level|default>)",
                ),
                (
                    "advisor-model",
                    "Set advisor model (<model|backend/model|default>)",
                ),
                ("reset", "Reset all settings to defaults"),
            ] {
                if query.is_empty() || sub.starts_with(&query) {
                    let fill = format!("{cmd} {sub}");
                    if seen.insert(fill.clone()) {
                        out.push((fill, desc.to_string()));
                    }
                }
            }
            return out;
        }
    }

    if let Some(rest) = trimmed.strip_prefix("/backend")
        && rest.starts_with(char::is_whitespace)
    {
        let prefix = rest.trim_start().to_ascii_lowercase();
        for b in picker_backends() {
            if prefix.is_empty()
                || b.id().to_ascii_lowercase().contains(&prefix)
                || b.display_name().to_ascii_lowercase().contains(&prefix)
            {
                let fill = format!("/backend {}", b.id());
                if seen.insert(fill.clone()) {
                    out.push((fill, b.display_name().to_string()));
                }
            }
            if out.len() >= MAX_SUGGESTIONS {
                break;
            }
        }
        return out;
    }

    if let Some(rest) = trimmed.strip_prefix("/model")
        && rest.starts_with(char::is_whitespace)
    {
        let query_lower = rest.trim_start().to_ascii_lowercase();
        push_model_suggestions(
            session,
            switcher,
            "/model",
            &query_lower,
            MAX_SUGGESTIONS,
            &mut seen,
            &mut out,
        );
    }

    out
}

fn push_model_suggestions(
    session: Option<&AcpSession>,
    switcher: &SessionSwitcher,
    cmd_prefix: &str,
    query_lower: &str,
    max_suggestions: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<(String, String)>,
) {
    if out.len() >= max_suggestions {
        return;
    }
    let (cur_preset, cur_id_owned, live) = match session {
        Some(sess) => (
            sess.backend_preset(),
            sess.backend_id().to_string(),
            sess.models()
                .try_read()
                .map(|g| g.available.clone())
                .unwrap_or_default(),
        ),
        None => {
            let preset = switcher.base_config.backend;
            let id = find_backend(&preset.to_string())
                .map(|b| b.id().to_string())
                .unwrap_or_else(|| preset.to_string());
            (preset, id, Vec::new())
        }
    };
    let cur_id = cur_id_owned.as_str();
    let cur_models = merge_models(live, cur_preset);

    if !query_lower.contains('/') {
        for m in &cur_models {
            if query_lower.is_empty()
                || m.id.to_ascii_lowercase().contains(query_lower)
                || m.name.to_ascii_lowercase().contains(query_lower)
            {
                let fill = format!("{cmd_prefix} {}", m.id);
                if seen.insert(fill.clone()) {
                    out.push((fill, format!("{} ({cur_id})", m.name)));
                }
                if out.len() >= max_suggestions {
                    return;
                }
            }
        }
    }

    for b in picker_backends() {
        let is_cur = backends_equivalent(b.preset(), cur_preset);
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
                || qualified.to_ascii_lowercase().contains(query_lower)
                || m.id.to_ascii_lowercase().contains(query_lower)
                || m.name.to_ascii_lowercase().contains(query_lower)
            {
                let fill = format!("{cmd_prefix} {qualified}");
                if seen.insert(fill.clone()) {
                    out.push((fill, format!("{} ({})", m.name, b.id())));
                }
                if out.len() >= max_suggestions {
                    return;
                }
            }
        }
    }
}

fn render_suggestions_popup(
    frame: &mut ratatui::Frame<'_>,
    input_area: Rect,
    suggestions: &[(String, String)],
    selected_idx: usize,
) {
    if input_area.y < 3 || suggestions.is_empty() {
        return;
    }
    let box_height = (suggestions.len() as u16 + 2).min(input_area.y);
    let box_width = input_area.width.min(96);
    let popup = Rect::new(
        input_area.x,
        input_area.y - box_height,
        box_width,
        box_height,
    );
    frame.render_widget(Clear, popup);

    let lines: Vec<Line<'static>> = suggestions
        .iter()
        .enumerate()
        .map(|(idx, (fill, desc))| {
            let is_selected = idx == selected_idx;
            let prefix = if is_selected { "▸ " } else { "  " };
            let style = if is_selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            Line::from(vec![
                Span::styled(format!("{prefix}{fill}"), style),
                Span::styled(format!("  — {desc}"), Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();

    let widget = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Suggestions (Tab: next | Shift+Tab: prev | Space: select) ")
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(widget, popup);
}

fn wrap_single_line(
    prefix: &str,
    prefix_style: Style,
    text: &str,
    body_style: Style,
    max_width: usize,
    out: &mut Vec<Line<'static>>,
) {
    let width = max_width.max(1);
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut current_len = 0usize;

    if !prefix.is_empty() {
        let p_len = UnicodeWidthStr::width(prefix);
        current_spans.push(Span::styled(prefix.to_string(), prefix_style));
        current_len += p_len;
    }

    let mut chunk = String::new();
    for grapheme in text.graphemes(true) {
        let gw = UnicodeWidthStr::width(grapheme);
        if current_len + gw > width && current_len > 0 {
            if !chunk.is_empty() {
                current_spans.push(Span::styled(std::mem::take(&mut chunk), body_style));
            }
            out.push(Line::from(std::mem::take(&mut current_spans)));
            current_len = 0;
        }
        chunk.push_str(grapheme);
        current_len += gw;
    }
    if !chunk.is_empty() {
        current_spans.push(Span::styled(chunk, body_style));
    }
    out.push(Line::from(current_spans));
}

fn history_prev(app: &mut TuiApp) {
    if app.history.is_empty() {
        return;
    }
    match app.history_idx {
        None => {
            app.draft_input = app.input.clone();
            let idx = app.history.len() - 1;
            app.history_idx = Some(idx);
            app.input = app.history[idx].clone();
            app.cursor = app.input.len();
        }
        Some(idx) if idx > 0 => {
            let next_idx = idx - 1;
            app.history_idx = Some(next_idx);
            app.input = app.history[next_idx].clone();
            app.cursor = app.input.len();
        }
        Some(_) => {}
    }
}

fn history_next(app: &mut TuiApp) {
    let Some(idx) = app.history_idx else {
        return;
    };
    if idx + 1 < app.history.len() {
        let next_idx = idx + 1;
        app.history_idx = Some(next_idx);
        app.input = app.history[next_idx].clone();
    } else {
        app.history_idx = None;
        app.input = std::mem::take(&mut app.draft_input);
    }
    app.cursor = app.input.len();
}

fn prev_grapheme_boundary(s: &str, idx: usize) -> usize {
    let clamped = idx.min(s.len());
    s.grapheme_indices(true)
        .take_while(|(byte_idx, _)| *byte_idx < clamped)
        .last()
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(0)
}

fn next_grapheme_boundary(s: &str, idx: usize) -> usize {
    let clamped = idx.min(s.len());
    s.grapheme_indices(true)
        .find(|(byte_idx, _)| *byte_idx > clamped)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

fn permission_mode_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::AutoRead => "auto-read",
        PermissionMode::Plan => "plan",
        PermissionMode::Ask => "ask",
        PermissionMode::AutoAll => "auto-all",
    }
}

fn read_permission_mode(session: Option<&AcpSession>) -> PermissionMode {
    session
        .and_then(|s| s.permission_mode().try_read().ok().map(|g| *g))
        .unwrap_or(PermissionMode::AutoRead)
}

fn read_current_model(session: Option<&AcpSession>) -> String {
    let Some(session) = session else {
        return "connecting...".to_string();
    };
    session
        .models()
        .try_read()
        .ok()
        .and_then(|g| g.current_model.clone())
        .unwrap_or_else(|| "default".to_string())
}

fn read_current_reasoning(session: Option<&AcpSession>) -> Option<String> {
    session?
        .models()
        .try_read()
        .ok()
        .and_then(|g| g.current_reasoning.clone())
        .filter(|s| !s.is_empty())
}

fn format_reasoning_desc(info: &ModelInfo, is_active: bool) -> String {
    let base = if info.name != info.id && !info.name.is_empty() {
        if let Some(d) = info.description.as_deref().filter(|s| !s.is_empty()) {
            format!("{} ({d})", info.name)
        } else {
            info.name.clone()
        }
    } else if let Some(d) = info.description.as_deref().filter(|s| !s.is_empty()) {
        d.to_string()
    } else {
        "effort level".to_string()
    };
    if is_active { format!("{base} *") } else { base }
}

fn parse_subagent_command(rest: &str) -> Result<(String, Option<String>, String), &'static str> {
    const USAGE: &str = "Usage: /subagent <backend|role[/backend]> [--model <id>] <prompt...> (roles: coder, designer, fast, custom)";
    let trimmed = rest.trim();
    let Some((backend, after_backend)) = split_first_token(trimmed) else {
        return Err(USAGE);
    };

    let rem = after_backend.trim_start();
    let (model, prompt) = if let Some(after_flag) = rem.strip_prefix("--model=") {
        let Some((model_id, after_model)) = split_first_token(after_flag) else {
            return Err(USAGE);
        };
        (Some(model_id.to_string()), after_model.trim_start())
    } else if rem == "--model" {
        return Err(USAGE);
    } else if let Some(after_flag) = rem
        .strip_prefix("--model")
        .filter(|s| s.starts_with(char::is_whitespace))
    {
        let Some((model_id, after_model)) = split_first_token(after_flag.trim_start()) else {
            return Err(USAGE);
        };
        (Some(model_id.to_string()), after_model.trim_start())
    } else {
        (None, rem)
    };

    if prompt.trim().is_empty() {
        return Err(USAGE);
    }
    Ok((backend.to_string(), model, prompt.trim().to_string()))
}

async fn write_permission_mode(session: &AcpSession, mode: PermissionMode) {
    *session.permission_mode().write().await = mode;
}

fn replay_resumed_session(app: &mut TuiApp, session: &AcpSession) {
    let Some(mode) = session.resumed_mode() else {
        return;
    };
    app.push_entry(
        TranscriptKind::System,
        format!("Resumed session {} via {mode}", session.session_id()),
    );
    for entry in session.restored_entries() {
        match entry {
            HistoryEntry::Turn { role, text, .. } => match role.as_str() {
                "user" => app.push_entry(TranscriptKind::User, text.clone()),
                "assistant" => app.push_entry(TranscriptKind::Assistant, text.clone()),
                other => app.push_entry(TranscriptKind::System, format!("[{other}] {text}")),
            },
            HistoryEntry::Tool {
                name,
                summary,
                is_error,
                ..
            } => {
                let kind = if *is_error {
                    TranscriptKind::Error
                } else {
                    TranscriptKind::Tool
                };
                app.push_entry(kind, format!("[harness:{name}] {summary}"));
            }
            HistoryEntry::Meta { .. } => {}
            HistoryEntry::Subagent {
                session_id,
                backend,
                model,
                worker,
                task_summary,
                status,
                role,
                ..
            } => {
                let role_note = role
                    .as_deref()
                    .filter(|r| !r.is_empty())
                    .map(|r| format!("{r}:"))
                    .unwrap_or_default();
                let model_note = model
                    .as_deref()
                    .filter(|m| !m.is_empty())
                    .map(|m| format!("/{m}"))
                    .unwrap_or_default();
                let worker_note = worker
                    .as_deref()
                    .filter(|w| !w.is_empty())
                    .map(|w| format!(" on {w}"))
                    .unwrap_or_default();
                app.push_entry(
                    TranscriptKind::System,
                    format!(
                        "[subagent {session_id}] ({role_note}{backend}{model_note}{worker_note}, {status}): {task_summary}"
                    ),
                );
            }
        }
    }
}

fn handle_history_command(app: &mut TuiApp, session: Option<&AcpSession>, rest: &str) {
    let limit = if rest.is_empty() {
        15
    } else {
        match rest.parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => {
                app.push_entry(TranscriptKind::Error, "Usage: /history [limit]".to_string());
                return;
            }
        }
    };

    let default_store;
    let store = match session {
        Some(s) => s.history_store(),
        None => {
            default_store = HistoryStore::default_store();
            &default_store
        }
    };
    let active_sid = session.map(|s| s.session_id()).unwrap_or("");

    match store.list_sessions(None, limit) {
        Ok(sessions) => {
            if sessions.is_empty() {
                app.push_entry(
                    TranscriptKind::System,
                    "No saved sessions found.".to_string(),
                );
                return;
            }
            let mut lines = vec![format!("Saved sessions (up to {limit}):")];
            for s in sessions {
                let marker = if s.session_id == active_sid { " *" } else { "" };
                let model = s
                    .model
                    .as_deref()
                    .filter(|m| !m.is_empty())
                    .unwrap_or("default");
                let preview = compact_preview(&s.preview, 50);
                lines.push(format!(
                    "  {} | {} | {} | {} turns | {}{}",
                    s.session_id, s.backend, model, s.turn_count, preview, marker
                ));
            }
            lines.push("Resume later with: mini_harness -r <id> or -c".to_string());
            app.push_entry(TranscriptKind::System, lines.join("\n"));
        }
        Err(err) => {
            app.push_entry(TranscriptKind::Error, format!("[history] {err}"));
        }
    }
}

async fn handle_session_command(
    app: &mut TuiApp,
    session: Option<&Arc<AcpSession>>,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    switch_tx: &mpsc::UnboundedSender<SwitchResult>,
    rest: &str,
) {
    let Some(session) = session else {
        app.push_entry(TranscriptKind::System, NOT_CONNECTED_MSG.to_string());
        return;
    };
    if rest.is_empty() || rest.eq_ignore_ascii_case("list") {
        match session.history_store().list_sessions(None, 50) {
            Ok(sessions) => {
                if sessions.is_empty() {
                    app.push_entry(
                        TranscriptKind::System,
                        "[session] No saved sessions found.".to_string(),
                    );
                    return;
                }
                let active_sid = session.session_id();
                let mut lines = vec![format!("Saved sessions ({}):", sessions.len())];
                for (idx, s) in sessions.iter().enumerate() {
                    let marker = if s.session_id == active_sid { " *" } else { "" };
                    let model = s
                        .model
                        .as_deref()
                        .filter(|m| !m.is_empty())
                        .unwrap_or("default");
                    let preview = compact_preview(&s.preview, 45);
                    lines.push(format!(
                        "  {}. {} | {} | {} | {} turns | {}{}",
                        idx + 1,
                        s.session_id,
                        s.backend,
                        model,
                        s.turn_count,
                        preview,
                        marker
                    ));
                }
                lines.push("Use: /session <index|id|prefix> or /session new".to_string());
                app.push_entry(TranscriptKind::System, lines.join("\n"));
            }
            Err(err) => {
                app.push_entry(TranscriptKind::Error, format!("[session] {err}"));
            }
        }
        return;
    }

    if app.busy || app.switching {
        app.push_entry(
            TranscriptKind::Error,
            "Cannot switch session while busy; press Ctrl+C to cancel first.".to_string(),
        );
        return;
    }

    let active_backend = session.backend();
    let (active_model, active_reasoning) = {
        let models_lock = session.models();
        let models = models_lock.read().await;
        (
            models
                .current_model
                .clone()
                .filter(|s| !s.trim().is_empty()),
            models
                .current_reasoning
                .clone()
                .filter(|s| !s.trim().is_empty()),
        )
    };
    let perm = read_permission_mode(Some(session.as_ref()));

    if rest.eq_ignore_ascii_case("new") {
        let label = find_backend(&active_backend.to_string())
            .map(|b| b.id().to_string())
            .unwrap_or_else(|| active_backend.to_string());
        app.push_entry(
            TranscriptKind::System,
            "[session] starting new session...".to_string(),
        );
        app.busy = true;
        app.switching = true;
        app.busy_since = Some(Instant::now());
        app.busy_activity = Some("Starting new session".to_string());
        app.spinner_idx = 0;

        let sw = switcher.clone();
        let g = guard.clone();
        let tx = switch_tx.clone();
        app.switch_task = Some(tokio::spawn(async move {
            let res = sw
                .connect_session(
                    &g,
                    active_backend,
                    active_model,
                    active_reasoning,
                    perm,
                    None,
                    sw.base_config.persist_history,
                    sw.base_config.disable_mcp,
                )
                .await
                .map(|sess| SwitchOutcome::SessionNew {
                    session: sess,
                    label,
                })
                .map_err(|err| ("[session] new session failed", format!("{err:#}")));
            let _ = tx.send(res);
        }));
        return;
    }

    let target_sid = match resolve_session_target(session.history_store(), rest) {
        Ok(id) => id,
        Err(err) => {
            app.push_entry(TranscriptKind::Error, format!("[session] {err}"));
            return;
        }
    };

    if target_sid == session.session_id() {
        app.push_entry(
            TranscriptKind::System,
            format!("[session] already on session {target_sid}"),
        );
        return;
    }

    let summary = session
        .history_store()
        .list_sessions(None, usize::MAX)
        .ok()
        .and_then(|list| list.into_iter().find(|s| s.session_id == target_sid));

    let target_backend = summary
        .as_ref()
        .and_then(|s| parse_backend_name(&s.backend).ok())
        .filter(|b| {
            *b != BackendPreset::Custom
                || active_backend == BackendPreset::Custom
                || switcher.base_config.custom_cmd.is_some()
        })
        .unwrap_or(active_backend);
    let label = find_backend(&target_backend.to_string())
        .map(|b| b.id().to_string())
        .unwrap_or_else(|| target_backend.to_string());
    let same_backend = backends_equivalent(target_backend, active_backend);
    let target_model = summary
        .as_ref()
        .and_then(|s| s.model.clone())
        .filter(|m| !m.trim().is_empty())
        .or(if same_backend { active_model } else { None });
    let target_reasoning = if same_backend { active_reasoning } else { None };

    app.push_entry(
        TranscriptKind::System,
        format!("[session] switching to {target_sid}..."),
    );
    app.busy = true;
    app.switching = true;
    app.busy_since = Some(Instant::now());
    app.busy_activity = Some(format!("Switching session to {target_sid}"));
    app.spinner_idx = 0;

    let sw = switcher.clone();
    let g = guard.clone();
    let tx = switch_tx.clone();
    app.switch_task = Some(tokio::spawn(async move {
        let res = sw
            .connect_session(
                &g,
                target_backend,
                target_model,
                target_reasoning,
                perm,
                Some(target_sid),
                sw.base_config.persist_history,
                sw.base_config.disable_mcp,
            )
            .await
            .map(|sess| SwitchOutcome::SessionResume {
                session: sess,
                label,
            })
            .map_err(|err| ("[session] switch failed", format!("{err:#}")));
        let _ = tx.send(res);
    }));
}

async fn handle_compact_command(
    app: &mut TuiApp,
    session: Option<&Arc<AcpSession>>,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    switch_tx: &mpsc::UnboundedSender<SwitchResult>,
    rest: &str,
) {
    let Some(session) = session else {
        app.push_entry(TranscriptKind::System, NOT_CONNECTED_MSG.to_string());
        return;
    };
    if app.busy || app.switching {
        app.push_entry(
            TranscriptKind::Error,
            "Cannot compact while busy; press Ctrl+C to cancel first.".to_string(),
        );
        return;
    }

    let fallback_turns: Vec<(String, String)> = app
        .transcript
        .iter()
        .filter_map(|entry| match entry.kind {
            TranscriptKind::User if !entry.text.trim().is_empty() => {
                Some(("user".to_string(), entry.text.clone()))
            }
            TranscriptKind::Assistant if !entry.text.trim().is_empty() => {
                Some(("assistant".to_string(), entry.text.clone()))
            }
            _ => None,
        })
        .collect();

    let settings = load_settings();
    let configured_model = if settings.compact_backend.is_some() || settings.compact_model.is_some()
    {
        format_compact_model_setting(&settings)
    } else {
        format!(
            "{}/{}",
            session.backend_id(),
            read_current_model(Some(session.as_ref()))
        )
    };

    app.push_entry(
        TranscriptKind::System,
        format!("[compact] compacting via {configured_model}..."),
    );
    app.busy = true;
    app.switching = true;
    app.busy_since = Some(Instant::now());
    app.busy_activity = Some(format!("Compacting via {configured_model}"));
    app.spinner_idx = 0;

    let s = Arc::clone(session);
    let sw = switcher.clone();
    let g = guard.clone();
    let tx = switch_tx.clone();
    let focus = (!rest.trim().is_empty()).then(|| rest.trim().to_string());
    app.switch_task = Some(tokio::spawn(async move {
        let res = compact_active_session(&s, &sw, &g, &fallback_turns, focus.as_deref())
            .await
            .map(SwitchOutcome::Compact)
            .map_err(|err| ("[compact] failed", format!("{err:#}")));
        let _ = tx.send(res);
    }));
}

fn handle_settings_command(app: &mut TuiApp, rest: &str) {
    let (sub, arg) = match split_first_token(rest) {
        Some((s, a)) => (s, a.trim()),
        None => ("show", ""),
    };

    match sub.to_ascii_lowercase().as_str() {
        "show" => {
            let settings = load_settings();
            let path = default_settings_path();
            let compact_backend = settings
                .compact_backend
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("<active backend> (default)");
            let compact_reasoning = settings
                .compact_reasoning
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("<active reasoning> (default)");
            let compact_timeout_secs = settings
                .compact_timeout_secs
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("default ({DEFAULT_COMPACT_TIMEOUT_SECS})"));
            app.push_entry(
                TranscriptKind::System,
                [
                    "Settings:",
                    &format!(
                        "  compact_model        = {}",
                        format_compact_model_setting(&settings)
                    ),
                    &format!("  compact_backend      = {compact_backend}"),
                    &format!("  compact_reasoning    = {compact_reasoning}"),
                    &format!("  compact_timeout_secs = {compact_timeout_secs}"),
                    &format!(
                        "  advisor_model        = {}",
                        format_advisor_model_setting(&settings)
                    ),
                    &crate::settings::format_subagent_settings(&settings)
                        .iter()
                        .map(|l| format!("  {l}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    &format!("  settings_file        = {}", path.display()),
                    "Commands: /settings show | /settings compact-model <model|backend/model|default> | /settings compact-reasoning <level|default> | /settings advisor-model <model|backend/model|default> | /settings reset",
                ]
                .join("\n"),
            );
        }
        "compact-model" | "advisor-model" => {
            let is_advisor = sub.eq_ignore_ascii_case("advisor-model");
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
                app.push_entry(
                    TranscriptKind::Error,
                    format!("Usage: /settings {cmd_name} <model|backend/model|default>"),
                );
                return;
            }
            let (backend_opt, model_opt) = parse_model_spec(arg);
            let normalized_backend = match backend_opt {
                Some(ref b) => match parse_backend_name(b) {
                    Ok(preset) => Some(
                        find_backend(&preset.to_string())
                            .map(|p| p.id().to_string())
                            .unwrap_or_else(|| preset.to_string()),
                    ),
                    Err(err) => {
                        app.push_entry(TranscriptKind::Error, format!("[settings] {err}"));
                        return;
                    }
                },
                None => None,
            };
            let mut settings = load_settings();
            if is_advisor {
                settings.advisor_backend = normalized_backend;
                settings.advisor_model = model_opt;
            } else {
                settings.compact_backend = normalized_backend;
                settings.compact_model = model_opt;
            }
            match save_settings(&settings) {
                Ok(path) => {
                    let formatted = if is_advisor {
                        format_advisor_model_setting(&settings)
                    } else {
                        format_compact_model_setting(&settings)
                    };
                    app.push_entry(
                        TranscriptKind::System,
                        format!(
                            "[settings] {field_name} set to {formatted} (saved to {})",
                            path.display()
                        ),
                    );
                }
                Err(err) => {
                    app.push_entry(
                        TranscriptKind::Error,
                        format!("[settings] failed to save settings: {err}"),
                    );
                }
            }
        }
        "compact-reasoning" => {
            if arg.is_empty() {
                app.push_entry(
                    TranscriptKind::Error,
                    "Usage: /settings compact-reasoning <level|default>".to_string(),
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
                    let shown = settings
                        .compact_reasoning
                        .as_deref()
                        .unwrap_or("<active reasoning> (default)");
                    app.push_entry(
                        TranscriptKind::System,
                        format!(
                            "[settings] compact_reasoning set to {shown} (saved to {})",
                            path.display()
                        ),
                    );
                }
                Err(err) => {
                    app.push_entry(
                        TranscriptKind::Error,
                        format!("[settings] failed to save settings: {err}"),
                    );
                }
            }
        }
        "role" | "subagent" => {
            let mut settings = load_settings();
            let applied = if sub.eq_ignore_ascii_case("role") {
                crate::settings::apply_role_command(&mut settings, arg)
            } else {
                crate::settings::apply_subagent_setting(&mut settings, arg)
            };
            match applied.and_then(|msg| save_settings(&settings).map(|p| (msg, p))) {
                Ok((msg, path)) => app.push_entry(
                    TranscriptKind::System,
                    format!("[settings] {msg} (saved to {})", path.display()),
                ),
                Err(err) => app.push_entry(TranscriptKind::Error, format!("[settings] {err}")),
            }
        }
        "reset" => {
            let settings = HarnessSettings::default();
            match save_settings(&settings) {
                Ok(path) => {
                    app.push_entry(
                        TranscriptKind::System,
                        format!(
                            "[settings] reset all settings to defaults (saved to {})",
                            path.display()
                        ),
                    );
                }
                Err(err) => {
                    app.push_entry(
                        TranscriptKind::Error,
                        format!("[settings] failed to reset settings: {err}"),
                    );
                }
            }
        }
        _ => {
            app.push_entry(
                TranscriptKind::Error,
                "Usage: /settings [show | compact-model <spec> | compact-reasoning <level> | advisor-model <spec> | role <role> <backend> <model> [reasoning] | subagent <key> <value> | reset]"
                    .to_string(),
            );
        }
    }
}

fn format_full_transcript(app: &TuiApp) -> String {
    let mut blocks = Vec::with_capacity(app.transcript.len());
    for entry in &app.transcript {
        let formatted = match entry.kind {
            TranscriptKind::User => format!("You: {}", entry.text),
            TranscriptKind::Assistant => format!("Assistant: {}", entry.text),
            TranscriptKind::Thought => format!("[thought] {}", entry.text),
            TranscriptKind::Tool
            | TranscriptKind::Blocked
            | TranscriptKind::System
            | TranscriptKind::Error => entry.text.clone(),
        };
        blocks.push(formatted);
    }
    if blocks.is_empty() {
        String::new()
    } else {
        format!("{}\n", blocks.join("\n\n"))
    }
}

fn short_session_id(session: Option<&AcpSession>) -> String {
    let sid = session.map(|s| s.session_id()).unwrap_or("");
    if sid.is_empty() {
        "session".to_string()
    } else {
        sid.chars()
            .take(8)
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }
}

fn default_transcript_export_path(session: Option<&AcpSession>) -> PathBuf {
    std::env::temp_dir().join(format!(
        "mini_harness_transcript_{}.txt",
        short_session_id(session)
    ))
}

fn export_transcript(
    app: &mut TuiApp,
    session: Option<&AcpSession>,
    guard: &WorkspaceGuard,
    path_arg: Option<&str>,
) {
    let dest = match path_arg.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match guard.resolve_for_write(raw) {
            Ok(resolved) => resolved,
            Err(err) => {
                app.push_entry(TranscriptKind::Error, format!("[export] {err}"));
                return;
            }
        },
        None => default_transcript_export_path(session),
    };

    if let Some(parent) = dest.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        app.push_entry(
            TranscriptKind::Error,
            format!("[export] Failed to create {}: {err}", parent.display()),
        );
        return;
    }

    let content = format_full_transcript(app);
    match std::fs::write(&dest, content.as_bytes()) {
        Ok(()) => {
            app.push_entry(
                TranscriptKind::System,
                format!("[export] Saved transcript to {}", dest.display()),
            );
        }
        Err(err) => {
            app.push_entry(
                TranscriptKind::Error,
                format!("[export] Failed to write {}: {err}", dest.display()),
            );
        }
    }
}

fn run_transcript_pager(
    app: &mut TuiApp,
    session: Option<&AcpSession>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
) {
    let path = default_transcript_export_path(session);
    let content = format_full_transcript(app);
    if let Err(err) = std::fs::write(&path, content.as_bytes()) {
        app.push_entry(
            TranscriptKind::Error,
            format!("[pager] Failed to write {}: {err}", path.display()),
        );
        return;
    }

    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);

    let pager_result = spawn_pager_on_file(&path);

    let _ = enable_raw_mode();
    if app.mouse_capture {
        let _ = execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture);
    } else {
        let _ = execute!(io::stdout(), EnterAlternateScreen);
    }
    let _ = terminal.clear();

    if let Err(err) = pager_result {
        app.push_entry(TranscriptKind::Error, format!("[pager] {err}"));
    }
}

fn spawn_pager_on_file(path: &Path) -> Result<(), String> {
    if let Ok(pager_env) = std::env::var("PAGER") {
        let parts: Vec<&str> = pager_env.split_whitespace().collect();
        if let Some((prog, args)) = parts.split_first()
            && std::process::Command::new(prog)
                .args(args)
                .arg(path)
                .status()
                .is_ok()
        {
            return Ok(());
        }
    }

    for (prog, args) in [("less", &["-R"][..]), ("more", &[][..])] {
        match std::process::Command::new(prog)
            .args(args)
            .arg(path)
            .status()
        {
            Ok(_) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("Failed to run {prog}: {err}")),
        }
    }

    Err("No pager available (set $PAGER or install less/more).".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_picker(
        active_backend: BackendPreset,
        active_model: Option<&str>,
        active_reasoning: Option<&str>,
    ) -> ModelPicker {
        ModelPicker::from_state(
            active_backend,
            Vec::new(),
            active_model.map(ToString::to_string),
            active_reasoning.map(ToString::to_string),
            Vec::new(),
            false,
        )
    }

    fn select_model_by_id(picker: &mut ModelPicker, model_id: &str) {
        let models = picker.models_for_selected_backend();
        let pos = models
            .iter()
            .position(|m| m.id == model_id)
            .unwrap_or_else(|| panic!("model {model_id} not found"));
        picker.model_idx = pos;
        picker.sync_reasoning_for_selection();
    }

    #[test]
    fn model_picker_per_model_and_per_backend_reasoning_levels() {
        let mut picker = test_picker(BackendPreset::Agy, Some("gemini-3.8-flash"), Some("medium"));
        let flash_levels: Vec<String> = picker
            .reasoning_levels_for_selection()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(flash_levels, vec!["low", "medium", "high"]);
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("medium"));

        select_model_by_id(&mut picker, "gemini-4-neon");
        let neon_levels: Vec<String> = picker
            .reasoning_levels_for_selection()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(neon_levels, vec!["low", "medium", "high", "xhigh"]);

        picker.switch_backend_next();
        assert_eq!(
            picker.selected_backend().map(|b| b.preset()),
            Some(BackendPreset::Claude)
        );
        select_model_by_id(&mut picker, "opus");
        let opus_levels: Vec<String> = picker
            .reasoning_levels_for_selection()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(
            opus_levels,
            vec!["default", "low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn model_picker_left_right_wraps_and_preserves_preferred_reasoning() {
        let mut picker = test_picker(BackendPreset::Agy, Some("gemini-4-neon"), Some("high"));
        assert_eq!(picker.selected_model_id().as_deref(), Some("gemini-4-neon"));
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("high"));

        // Right wraps from xhigh -> low; Left wraps back low -> xhigh.
        picker.move_reasoning_right();
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("xhigh"));
        picker.move_reasoning_right();
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("low"));
        picker.move_reasoning_left();
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("xhigh"));

        // Stepping down to gemini-3.8-flash clamps display to a valid 3.8-flash level,
        // without clobbering preferred_reasoning ("xhigh").
        select_model_by_id(&mut picker, "gemini-3.8-flash");
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("high"));

        // Moving back up to gemini-4-hydrogen restores xhigh via preferred_reasoning.
        select_model_by_id(&mut picker, "gemini-4-hydrogen");
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("xhigh"));

        // Also verify move_model_up/down syncs reasoning directly.
        // In GEMINI_MODELS order: 0=neon, 1=hydrogen, 2=carbon, 3=argon, 4=3.8-flash.
        picker.move_model_up(); // -> neon
        assert_eq!(picker.selected_model_id().as_deref(), Some("gemini-4-neon"));
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("xhigh"));
        picker.move_model_up(); // wraps -> 3.8-flash
        assert_eq!(
            picker.selected_model_id().as_deref(),
            Some("gemini-3.8-flash")
        );
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("high"));
        picker.move_model_down(); // wraps -> neon
        assert_eq!(picker.selected_model_id().as_deref(), Some("gemini-4-neon"));
        assert_eq!(picker.selected_reasoning_id().as_deref(), Some("xhigh"));
    }

    #[test]
    fn model_picker_model_without_reasoning_is_safe_noop() {
        let live_models = vec![
            ModelInfo {
                id: "gpt-oss-120b-medium".to_string(),
                name: "GPT-OSS 120B".to_string(),
                description: None,
            },
            ModelInfo {
                id: "gemini-4-neon".to_string(),
                name: "Gemini 4 Neon".to_string(),
                description: None,
            },
        ];
        let mut picker = ModelPicker::from_state(
            BackendPreset::Agy,
            live_models,
            Some("gpt-oss-120b-medium".to_string()),
            None,
            Vec::new(),
            true,
        );
        assert_eq!(
            picker.selected_model_id().as_deref(),
            Some("gpt-oss-120b-medium")
        );
        assert!(picker.reasoning_levels_for_selection().is_empty());
        assert_eq!(picker.selected_reasoning_id(), None);

        picker.move_reasoning_left();
        picker.move_reasoning_right();
        assert_eq!(picker.selected_reasoning_id(), None);
        assert_eq!(picker.reasoning_idx, 0);
    }
}
