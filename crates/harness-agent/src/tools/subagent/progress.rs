use super::*;

pub(super) const PROGRESS_DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(250);
pub(super) const PROGRESS_DELTA_FLUSH_BYTES: usize = 256;
pub(super) const PROGRESS_MAX_TEXT_BYTES: usize = 512;

pub(super) fn now_ts_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(super) fn clamp_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

pub(super) struct ProgressEmitter {
    pub(super) tx: mpsc::Sender<BrokerProgress>,
    pub(super) task_id: u64,
    pub(super) depth: u32,
    pub(super) delta_buf: String,
    pub(super) delta_since: Option<tokio::time::Instant>,
}

impl ProgressEmitter {
    pub(super) fn new(tx: mpsc::Sender<BrokerProgress>, task_id: u64, depth: usize) -> Self {
        Self {
            tx,
            task_id,
            depth: u32::try_from(depth).unwrap_or(u32::MAX),
            delta_buf: String::new(),
            delta_since: None,
        }
    }

    pub(super) fn flush_deadline(&self) -> Option<tokio::time::Instant> {
        if self.delta_buf.is_empty() {
            return None;
        }
        self.delta_since
            .map(|since| since + PROGRESS_DELTA_FLUSH_INTERVAL)
    }

    pub(super) fn emit(
        &self,
        kind: &str,
        tool: Option<String>,
        summary: Option<String>,
        text: Option<String>,
        is_error: bool,
    ) {
        let progress = BrokerProgress {
            task_id: self.task_id,
            depth: self.depth,
            ts_ms: now_ts_ms(),
            kind: kind.to_string(),
            tool,
            summary: summary.map(|s| clamp_utf8_bytes(&s, PROGRESS_MAX_TEXT_BYTES)),
            text: text.map(|s| clamp_utf8_bytes(&s, PROGRESS_MAX_TEXT_BYTES)),
            is_error,
        };
        // Never block the collector on a slow consumer; drop if bounded channel is full.
        let _ = self.tx.try_send(progress);
    }

    pub(super) fn push_text_delta(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if self.delta_buf.is_empty() {
            self.delta_since = Some(tokio::time::Instant::now());
        }
        self.delta_buf.push_str(chunk);
        if self.delta_buf.len() >= PROGRESS_DELTA_FLUSH_BYTES
            || self
                .delta_since
                .is_some_and(|t| t.elapsed() >= PROGRESS_DELTA_FLUSH_INTERVAL)
        {
            self.flush_text_delta();
        }
    }

    pub(super) fn flush_text_delta(&mut self) {
        if self.delta_buf.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.delta_buf);
        self.delta_since = None;
        self.emit("text_delta", None, None, Some(text), false);
    }
}
