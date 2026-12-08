use super::*;

pub(super) const MAX_POPUP_ROWS: usize = 8;

/// RAII guard that enables terminal raw mode and bracketed paste on entry,
/// and unconditionally restores cooked mode on drop (return, error, or panic).
pub(super) struct RawModeGuard {
    pub(super) active: bool,
}

impl RawModeGuard {
    pub(super) fn enter() -> io::Result<Self> {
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
pub(super) fn sanitize_pasted_text(text: &str) -> String {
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

pub(super) fn grapheme_display_width(g: &str) -> usize {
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

pub(super) fn advance_display_cols(mut col: usize, s: &str, term_cols: usize) -> usize {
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
pub(super) fn compute_cursor_layout(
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
pub(super) fn compute_cursor_pos(
    prompt: &str,
    buf: &str,
    cursor_byte: usize,
    term_cols: u16,
) -> (u16, u16, u16) {
    let (total_rows, cursor_row, cursor_col, _) =
        compute_cursor_layout(prompt, buf, cursor_byte, term_cols);
    (total_rows, cursor_row, cursor_col)
}

pub(super) fn truncate_to_display_width(s: &str, max_cols: usize) -> String {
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
pub(super) struct LineEditor {
    pub(super) buf: String,
    pub(super) cursor: usize,
    pub(super) history: Vec<String>,
    pub(super) history_idx: Option<usize>,
    pub(super) draft: String,
    pub(super) prev_cursor_row: u16,
    pub(super) popup_dismissed: bool,
    pub(super) popup_selected: usize,
    pub(super) popup_touched: bool,
}

impl LineEditor {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn reset_prompt(&mut self) {
        self.buf.clear();
        self.cursor = 0;
        self.history_idx = None;
        self.draft.clear();
        self.prev_cursor_row = 0;
        self.popup_dismissed = false;
        self.popup_selected = 0;
        self.popup_touched = false;
    }

    pub(super) fn on_buffer_edited(&mut self) {
        self.history_idx = None;
        self.popup_dismissed = false;
        self.popup_selected = 0;
        self.popup_touched = false;
    }

    pub(super) fn insert_char(&mut self, c: char) {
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

    pub(super) fn insert_paste(&mut self, data: &str) {
        let clean = sanitize_pasted_text(data);
        if clean.is_empty() {
            return;
        }
        self.buf.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.on_buffer_edited();
    }

    pub(super) fn prev_grapheme_boundary(&self) -> Option<usize> {
        if self.cursor == 0 {
            return None;
        }
        self.buf[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map(|(idx, _)| idx)
    }

    pub(super) fn next_grapheme_boundary(&self) -> Option<usize> {
        if self.cursor >= self.buf.len() {
            return None;
        }
        self.buf[self.cursor..]
            .grapheme_indices(true)
            .next()
            .map(|(rel, g)| self.cursor + rel + g.len())
    }

    pub(super) fn move_left(&mut self) {
        if let Some(idx) = self.prev_grapheme_boundary() {
            self.cursor = idx;
        }
    }

    pub(super) fn move_right(&mut self) {
        if let Some(next) = self.next_grapheme_boundary() {
            self.cursor = next;
        }
    }

    pub(super) fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub(super) fn move_end(&mut self) {
        self.cursor = self.buf.len();
    }

    pub(super) fn prev_word_boundary(&self) -> usize {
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

    pub(super) fn next_word_boundary(&self) -> usize {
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

    pub(super) fn move_word_left(&mut self) {
        self.cursor = self.prev_word_boundary();
    }

    pub(super) fn move_word_right(&mut self) {
        self.cursor = self.next_word_boundary();
    }

    pub(super) fn backspace(&mut self) -> bool {
        if let Some(prev) = self.prev_grapheme_boundary() {
            self.buf.drain(prev..self.cursor);
            self.cursor = prev;
            self.on_buffer_edited();
            return true;
        }
        false
    }

    pub(super) fn delete_char(&mut self) -> bool {
        if let Some(next) = self.next_grapheme_boundary() {
            self.buf.drain(self.cursor..next);
            self.on_buffer_edited();
            return true;
        }
        false
    }

    pub(super) fn delete_word_backward(&mut self) -> bool {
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

    pub(super) fn delete_to_start(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.buf.drain(0..self.cursor);
        self.cursor = 0;
        self.on_buffer_edited();
        true
    }

    pub(super) fn delete_to_end(&mut self) -> bool {
        if self.cursor >= self.buf.len() {
            return false;
        }
        self.buf.truncate(self.cursor);
        self.on_buffer_edited();
        true
    }

    pub(super) fn clear_line(&mut self) {
        self.buf.clear();
        self.cursor = 0;
        self.on_buffer_edited();
    }

    pub(super) fn push_history(&mut self, line: &str) -> bool {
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

    pub(super) fn history_up(&mut self) -> bool {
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

    pub(super) fn history_down(&mut self) -> bool {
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
