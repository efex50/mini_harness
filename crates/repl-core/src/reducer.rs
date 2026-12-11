//! Pure streaming reducer: [`SessionEvent`]s to append-only [`TranscriptOp`]s.
//!
//! Every `Append` is followed by exactly one `Finish`. Text and thought blocks stream live and get
//! unbalanced code fences closed just before they finish. Tool output is held back until the tool
//! ends, because the fence wrapping it must be longer than any backtick run inside it.

use std::collections::HashSet;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::api::{BlockId, BlockKind, FinishStatus, SessionEvent, TranscriptBlock, TranscriptOp};

/// Held-back output per tool call.
const MAX_TOOL_OUTPUT: usize = 1024 * 1024;
const TRUNCATED_NOTE: &str = "\n… [output truncated]";
/// Blocks retained for snapshots; the oldest finished ones are dropped beyond this.
const MAX_BLOCKS: usize = 5000;
const MAX_TITLE_COLS: usize = 120;

/// Removes control characters except `\n` and `\t` (C0, plus DEL and C1).
pub fn strip_controls(text: &str) -> String {
    text.chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

/// Sanitizes a label to one line of bounded display width.
fn clean_title(title: &str) -> String {
    let flat = strip_controls(&title.replace(['\n', '\t', '\r'], " "));
    let mut out = String::new();
    let mut cols = 0;
    for grapheme in flat.graphemes(true) {
        cols += grapheme.width();
        if cols > MAX_TITLE_COLS {
            out.push('…');
            break;
        }
        out.push_str(grapheme);
    }
    out
}

/// Returns the fence still open at the end of `text`, as `(character, length)`.
fn open_fence(text: &str) -> Option<(char, usize)> {
    let mut open: Option<(char, usize)> = None;
    for line in text.split('\n') {
        let body = line.trim_start_matches(' ');
        if line.len() - body.len() > 3 {
            continue;
        }
        let Some(ch) = body.chars().next().filter(|c| matches!(c, '`' | '~')) else {
            continue;
        };
        let run = body.chars().take_while(|&c| c == ch).count();
        if run < 3 {
            continue;
        }
        let rest = &body[run..];
        match open {
            None if ch == '~' || !rest.contains('`') => open = Some((ch, run)),
            Some((open_ch, len)) if ch == open_ch && run >= len && rest.trim().is_empty() => {
                open = None;
            }
            _ => {}
        }
    }
    open
}

/// Wraps raw output in a backtick fence one longer than any run it contains (at least three).
fn fence_wrap(content: &str) -> String {
    let longest = content.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    let newline = if content.ends_with('\n') { "" } else { "\n" };
    format!("{fence}\n{content}{newline}{fence}\n")
}

struct OpenTool {
    turn: u64,
    call_id: String,
    id: BlockId,
    output: String,
    truncated: bool,
}

#[derive(Default)]
pub struct TranscriptReducer {
    next_id: u64,
    blocks: Vec<TranscriptBlock>,
    /// The streaming assistant or thought block, with its turn.
    stream: Option<(u64, BlockId, BlockKind)>,
    tools: Vec<OpenTool>,
    done_tools: HashSet<(u64, String)>,
    /// Highest turn that has ended; its events and older ones are ignored.
    closed_turn: Option<u64>,
}

impl TranscriptReducer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn blocks(&self) -> &[TranscriptBlock] {
        &self.blocks
    }

    pub fn apply(&mut self, event: &SessionEvent) -> Vec<TranscriptOp> {
        let mut ops = Vec::new();
        let turn = event.turn();
        if self.closed_turn.is_some_and(|closed| turn <= closed) {
            return ops;
        }
        match event {
            SessionEvent::TextDelta { text, .. } => {
                self.stream_delta(turn, BlockKind::Assistant, text, &mut ops);
            }
            SessionEvent::ThoughtDelta { text, .. } => {
                self.stream_delta(turn, BlockKind::Thought, text, &mut ops);
            }
            SessionEvent::ToolStart { call_id, title, .. } => {
                self.start_tool(turn, call_id, title, &mut ops);
            }
            SessionEvent::ToolTitle { call_id, title, .. } => {
                self.update_tool_title(turn, call_id, title, &mut ops);
            }
            SessionEvent::ToolDelta { call_id, text, .. } => {
                let clean = strip_controls(text);
                if !clean.is_empty()
                    && let Some(index) = self.start_tool(turn, call_id, call_id, &mut ops)
                {
                    push_capped(&mut self.tools[index], &clean);
                }
            }
            SessionEvent::ToolEnd { call_id, ok, .. } => {
                if let Some(index) = self.start_tool(turn, call_id, call_id, &mut ops) {
                    let status = if *ok {
                        FinishStatus::Complete
                    } else {
                        FinishStatus::Failed
                    };
                    self.finish_tool(index, status, &mut ops);
                }
            }
            SessionEvent::TurnEnd { .. } => {
                self.close_turn(turn, FinishStatus::Complete, &mut ops);
            }
            SessionEvent::Interrupted { .. } => {
                self.close_turn(turn, FinishStatus::Interrupted, &mut ops);
            }
            SessionEvent::Error { message, .. } => {
                self.close_turn(turn, FinishStatus::Failed, &mut ops);
                ops.extend(self.push_complete(BlockKind::Error, None, message));
            }
            SessionEvent::ApprovalRequested { .. } => {}
        }
        ops
    }

    /// Appends an already finished block (user input, system output, errors).
    pub fn push_complete(
        &mut self,
        kind: BlockKind,
        title: Option<&str>,
        text: &str,
    ) -> Vec<TranscriptOp> {
        let mut ops = Vec::new();
        let id = self.open_block(kind, title, &mut ops);
        self.delta(id, strip_controls(text), &mut ops);
        self.heal(id, &mut ops);
        self.finish(id, FinishStatus::Complete, &mut ops);
        ops
    }

    /// Finishes every open block and ignores further events up to and including `turn`.
    pub fn abort_turn(&mut self, turn: u64, status: FinishStatus) -> Vec<TranscriptOp> {
        let mut ops = Vec::new();
        self.close_turn(turn, status, &mut ops);
        ops
    }

    /// Finishes open blocks, then empties the transcript.
    pub fn clear(&mut self) -> Vec<TranscriptOp> {
        let mut ops = Vec::new();
        self.finish_open(FinishStatus::Interrupted, &mut ops);
        self.blocks.clear();
        ops.push(TranscriptOp::Clear);
        ops
    }

    fn close_turn(&mut self, turn: u64, status: FinishStatus, ops: &mut Vec<TranscriptOp>) {
        self.finish_open(status, ops);
        self.done_tools.clear();
        self.closed_turn = Some(self.closed_turn.map_or(turn, |closed| closed.max(turn)));
    }

    fn finish_open(&mut self, status: FinishStatus, ops: &mut Vec<TranscriptOp>) {
        self.finish_stream(status, ops);
        while !self.tools.is_empty() {
            self.finish_tool(0, status, ops);
        }
    }

    fn stream_delta(
        &mut self,
        turn: u64,
        kind: BlockKind,
        text: &str,
        ops: &mut Vec<TranscriptOp>,
    ) {
        let clean = strip_controls(text);
        // Opening a block for an empty chunk would make output depend on how text was split.
        if clean.is_empty() {
            return;
        }
        let id = match self.stream {
            Some((t, id, k)) if t == turn && k == kind => id,
            _ => {
                self.finish_stream(FinishStatus::Complete, ops);
                let id = self.open_block(kind, None, ops);
                self.stream = Some((turn, id, kind));
                id
            }
        };
        self.delta(id, clean, ops);
    }

    /// Returns the index of the open tool block, opening one if needed. `None` once it ended.
    fn start_tool(
        &mut self,
        turn: u64,
        call_id: &str,
        title: &str,
        ops: &mut Vec<TranscriptOp>,
    ) -> Option<usize> {
        if let Some(index) = self
            .tools
            .iter()
            .position(|t| t.turn == turn && t.call_id == call_id)
        {
            return Some(index);
        }
        if self.done_tools.contains(&(turn, call_id.to_string())) {
            return None;
        }
        self.finish_stream(FinishStatus::Complete, ops);
        let id = self.open_block(BlockKind::Tool, Some(title), ops);
        self.tools.push(OpenTool {
            turn,
            call_id: call_id.to_string(),
            id,
            output: String::new(),
            truncated: false,
        });
        Some(self.tools.len() - 1)
    }

    fn update_tool_title(
        &mut self,
        turn: u64,
        call_id: &str,
        title: &str,
        ops: &mut Vec<TranscriptOp>,
    ) {
        let Some(tool) = self
            .tools
            .iter()
            .find(|t| t.turn == turn && t.call_id == call_id)
        else {
            return;
        };
        let cleaned = clean_title(title);
        if cleaned.trim().is_empty() {
            return;
        }
        let id = tool.id;
        if let Some(block) = self.block_mut(id) {
            if block.title.as_deref() == Some(cleaned.as_str()) {
                return;
            }
            block.title = Some(cleaned.clone());
        }
        ops.push(TranscriptOp::UpdateTitle { id, title: cleaned });
    }

    fn finish_tool(&mut self, index: usize, status: FinishStatus, ops: &mut Vec<TranscriptOp>) {
        let mut tool = self.tools.remove(index);
        if tool.truncated {
            tool.output.push_str(TRUNCATED_NOTE);
        }
        if !tool.output.is_empty() {
            self.delta(tool.id, fence_wrap(&tool.output), ops);
        }
        self.finish(tool.id, status, ops);
        self.done_tools.insert((tool.turn, tool.call_id));
    }

    fn finish_stream(&mut self, status: FinishStatus, ops: &mut Vec<TranscriptOp>) {
        if let Some((_, id, _)) = self.stream.take() {
            self.heal(id, ops);
            self.finish(id, status, ops);
        }
    }

    fn open_block(
        &mut self,
        kind: BlockKind,
        title: Option<&str>,
        ops: &mut Vec<TranscriptOp>,
    ) -> BlockId {
        if self.blocks.len() >= MAX_BLOCKS
            && let Some(oldest) = self.blocks.iter().position(|b| b.status.is_some())
        {
            self.blocks.remove(oldest);
        }
        self.next_id += 1;
        let block = TranscriptBlock {
            id: BlockId(self.next_id),
            kind,
            title: title.map(clean_title),
            text: String::new(),
            status: None,
        };
        self.blocks.push(block.clone());
        ops.push(TranscriptOp::Append { block });
        BlockId(self.next_id)
    }

    fn block_mut(&mut self, id: BlockId) -> Option<&mut TranscriptBlock> {
        self.blocks.iter_mut().rev().find(|b| b.id == id)
    }

    fn delta(&mut self, id: BlockId, text: String, ops: &mut Vec<TranscriptOp>) {
        if text.is_empty() {
            return;
        }
        if let Some(block) = self.block_mut(id) {
            block.text.push_str(&text);
        }
        ops.push(TranscriptOp::Delta { id, text });
    }

    fn heal(&mut self, id: BlockId, ops: &mut Vec<TranscriptOp>) {
        let Some(block) = self.block_mut(id) else {
            return;
        };
        let Some((ch, len)) = open_fence(&block.text) else {
            return;
        };
        let newline = if block.text.ends_with('\n') { "" } else { "\n" };
        let closing = format!("{newline}{}\n", ch.to_string().repeat(len));
        self.delta(id, closing, ops);
    }

    fn finish(&mut self, id: BlockId, status: FinishStatus, ops: &mut Vec<TranscriptOp>) {
        if let Some(block) = self.block_mut(id) {
            block.status = Some(status);
        }
        ops.push(TranscriptOp::Finish { id, status });
    }
}

fn push_capped(tool: &mut OpenTool, chunk: &str) {
    if tool.truncated {
        return;
    }
    let mut take = chunk.len().min(MAX_TOOL_OUTPUT - tool.output.len());
    while !chunk.is_char_boundary(take) {
        take -= 1;
    }
    tool.output.push_str(&chunk[..take]);
    tool.truncated = take < chunk.len();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(turn: u64, s: &str) -> SessionEvent {
        SessionEvent::TextDelta {
            turn,
            text: s.into(),
        }
    }

    fn tool_start(turn: u64, id: &str) -> SessionEvent {
        SessionEvent::ToolStart {
            turn,
            call_id: id.into(),
            title: format!("run {id}"),
        }
    }

    fn tool_delta(turn: u64, id: &str, s: &str) -> SessionEvent {
        SessionEvent::ToolDelta {
            turn,
            call_id: id.into(),
            text: s.into(),
        }
    }

    fn tool_end(turn: u64, id: &str, ok: bool) -> SessionEvent {
        SessionEvent::ToolEnd {
            turn,
            call_id: id.into(),
            ok,
        }
    }

    fn run(events: &[SessionEvent]) -> (TranscriptReducer, Vec<TranscriptOp>) {
        let mut reducer = TranscriptReducer::new();
        let ops = events.iter().flat_map(|e| reducer.apply(e)).collect();
        (reducer, ops)
    }

    fn assert_paired(ops: &[TranscriptOp]) {
        let mut open = HashSet::new();
        let mut seen = HashSet::new();
        for op in ops {
            match op {
                TranscriptOp::Append { block } => {
                    assert!(seen.insert(block.id), "duplicate append");
                    open.insert(block.id);
                }
                TranscriptOp::Delta { id, .. } | TranscriptOp::UpdateTitle { id, .. } => {
                    assert!(open.contains(id), "delta/title outside block")
                }
                TranscriptOp::Finish { id, .. } => assert!(open.remove(id), "finish without open"),
                TranscriptOp::Clear => assert!(open.is_empty(), "clear with open blocks"),
            }
        }
        assert!(open.is_empty(), "unfinished blocks: {open:?}");
    }

    #[test]
    fn split_invariance_for_text_and_tool_output() {
        let source = "héllo 🦀\n```rust\nfn x() {}\r\n\u{1b}tail";
        let (whole, _) = run(&[
            text(1, source),
            tool_start(1, "a"),
            tool_delta(1, "a", source),
            tool_end(1, "a", true),
            SessionEvent::TurnEnd { turn: 1 },
        ]);
        let cuts: Vec<usize> = (0..=source.len())
            .filter(|&i| source.is_char_boundary(i))
            .collect();
        for &i in &cuts {
            for &j in cuts.iter().filter(|&&j| j >= i) {
                let parts = [&source[..i], &source[i..j], &source[j..]];
                let mut events: Vec<SessionEvent> = parts.iter().map(|p| text(1, p)).collect();
                events.push(tool_start(1, "a"));
                events.extend(parts.iter().map(|p| tool_delta(1, "a", p)));
                events.push(tool_end(1, "a", true));
                events.push(SessionEvent::TurnEnd { turn: 1 });
                let (split, ops) = run(&events);
                assert_paired(&ops);
                assert_eq!(split.blocks(), whole.blocks(), "split at {i},{j}");
            }
        }
    }

    #[test]
    fn interleaved_parallel_tools_stay_separate() {
        let (reducer, ops) = run(&[
            tool_start(1, "a"),
            tool_start(1, "b"),
            tool_delta(1, "a", "A1 "),
            tool_delta(1, "b", "B1 "),
            text(1, "meanwhile"),
            tool_delta(1, "a", "A2"),
            tool_end(1, "b", false),
            tool_end(1, "a", true),
            tool_delta(1, "a", "late"),
            tool_end(1, "a", true),
            SessionEvent::TurnEnd { turn: 1 },
        ]);
        assert_paired(&ops);
        let blocks = reducer.blocks();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].text, "```\nA1 A2\n```\n");
        assert_eq!(blocks[0].status, Some(FinishStatus::Complete));
        assert_eq!(blocks[1].text, "```\nB1 \n```\n");
        assert_eq!(blocks[1].status, Some(FinishStatus::Failed));
        assert_eq!(blocks[2].text, "meanwhile");
    }

    #[test]
    fn every_append_finishes_on_error_interrupt_and_clear() {
        for (end, status) in [
            (
                SessionEvent::Error {
                    turn: 1,
                    message: "boom".into(),
                },
                FinishStatus::Failed,
            ),
            (
                SessionEvent::Interrupted { turn: 1 },
                FinishStatus::Interrupted,
            ),
        ] {
            let (mut reducer, mut ops) = run(&[
                SessionEvent::ThoughtDelta {
                    turn: 1,
                    text: "hm".into(),
                },
                tool_start(1, "a"),
                tool_start(1, "b"),
                text(1, "partial"),
                end,
            ]);
            assert_paired(&ops);
            assert_eq!(reducer.blocks()[1].status, Some(status));
            ops.extend(reducer.apply(&text(1, "stale")));
            ops.extend(reducer.apply(&text(2, "next")));
            ops.extend(reducer.clear());
            assert_paired(&ops);
            assert!(reducer.blocks().is_empty());
            assert!(!format!("{ops:?}").contains("stale"));
        }
    }

    #[test]
    fn heals_unbalanced_fences() {
        for (input, healed) in [
            ("```rust\nlet a;", "```rust\nlet a;\n```\n"),
            ("````\n```\n", "````\n```\n````\n"),
            ("~~~\nx\n```\n", "~~~\nx\n```\n~~~\n"),
            ("```\nx\n```", "```\nx\n```"),
            ("inline ``` ticks", "inline ``` ticks"),
            ("``` a`b\n", "``` a`b\n"),
            ("    ```\n", "    ```\n"),
        ] {
            let (reducer, _) = run(&[text(1, input), SessionEvent::TurnEnd { turn: 1 }]);
            assert_eq!(reducer.blocks()[0].text, healed, "input {input:?}");
        }
    }

    #[test]
    fn tool_fence_is_longer_than_content_and_controls_are_stripped() {
        let (reducer, _) = run(&[
            tool_delta(1, "a", "\u{1b}[31m````x\u{7}\r\n\tok\n"),
            tool_end(1, "a", true),
        ]);
        assert_eq!(reducer.blocks()[0].text, "`````\n[31m````x\n\tok\n`````\n");
    }

    #[test]
    fn tool_title_updates_open_block_and_ignores_closed() {
        let (reducer, ops) = run(&[
            tool_start(1, "a"),
            SessionEvent::ToolTitle {
                turn: 1,
                call_id: "a".into(),
                title: "MCP Tool edit".into(),
            },
            SessionEvent::ToolTitle {
                turn: 1,
                call_id: "a".into(),
                title: "MCP Tool edit".into(),
            },
            tool_end(1, "a", true),
            SessionEvent::ToolTitle {
                turn: 1,
                call_id: "a".into(),
                title: "late title".into(),
            },
        ]);
        assert_paired(&ops);
        assert_eq!(reducer.blocks()[0].title.as_deref(), Some("MCP Tool edit"));
        let title_ops: Vec<_> = ops
            .iter()
            .filter(|op| matches!(op, TranscriptOp::UpdateTitle { .. }))
            .collect();
        assert_eq!(title_ops.len(), 1);
    }

    #[test]
    fn tool_output_is_capped() {
        let chunk = "é".repeat(MAX_TOOL_OUTPUT);
        let (reducer, _) = run(&[tool_delta(1, "a", &chunk), tool_end(1, "a", true)]);
        let body = &reducer.blocks()[0].text;
        assert!(body.contains("[output truncated]"));
        assert!(body.len() < MAX_TOOL_OUTPUT + 100);
    }
}
