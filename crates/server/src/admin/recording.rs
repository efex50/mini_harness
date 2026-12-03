//! Server-side asciinema v2 (`.cast`) session recording for admin remote shells (F2).

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

/// Maximum size of a single `.cast` recording file (64 MiB).
pub const MAX_RECORDING_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum number of retained `.cast` recordings.
pub const MAX_RECORDINGS_COUNT: usize = 500;
/// Maximum combined byte size of retained `.cast` recordings (2 GiB).
pub const MAX_RECORDINGS_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Bounded channel capacity between the WS shell loop and the recording writer task.
pub const RECORDING_CHANNEL_BOUND: usize = 256;
/// Maximum interval between `BufWriter` flushes while a recording is active.
pub const RECORDING_FLUSH_INTERVAL: Duration = Duration::from_millis(200);
/// Maximum length of a safe recording identifier (`<shell_id>-<unix_ms>`).
pub const MAX_RECORDING_ID_LEN: usize = 128;

const TRUNCATED_MARKER: &str = "\r\n[recording truncated]\r\n";

/// Server-side policy controlling remote shell session recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ShellRecording {
    Off,
    #[default]
    Optional,
    Required,
}

impl ShellRecording {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Optional => "optional",
            Self::Required => "required",
        }
    }
}

/// Metadata persisted as one JSON line in `recordings/index.jsonl` when a recording finishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingRecord {
    pub id: String,
    pub shell_id: String,
    pub worker: String,
    pub actor: String,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub bytes: u64,
    pub width: u16,
    pub height: u16,
    pub file: String,
    pub truncated: bool,
    pub input_recorded: bool,
    #[serde(default)]
    pub dropped_events: u64,
}

#[derive(Serialize)]
struct CastEnv<'a> {
    #[serde(rename = "TERM")]
    term: &'a str,
}

#[derive(Serialize)]
struct CastHeader<'a> {
    version: u8,
    width: u16,
    height: u16,
    timestamp: u64,
    env: CastEnv<'a>,
    title: String,
}

/// Returns `<dir of tokens.json>/recordings`.
pub fn default_recordings_dir_for(token_store: &Path) -> PathBuf {
    token_store
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("recordings"))
        .unwrap_or_else(|| PathBuf::from("recordings"))
}

/// Validates that a recording ID is a safe single-component ASCII filename stem (`[A-Za-z0-9_-]+`).
pub fn is_safe_recording_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_RECORDING_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Streaming UTF-8 decoder that buffers incomplete trailing multibyte sequences across chunks
/// and lossily replaces only genuinely invalid byte sequences with U+FFFD.
#[derive(Default)]
pub struct Utf8ChunkDecoder {
    pending: Vec<u8>,
}

impl Utf8ChunkDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        let owned;
        let buf: &[u8] = if self.pending.is_empty() {
            chunk
        } else {
            let mut combined = std::mem::take(&mut self.pending);
            combined.extend_from_slice(chunk);
            owned = combined;
            &owned
        };

        let mut out = String::with_capacity(buf.len());
        let mut pos = 0;
        while pos < buf.len() {
            match std::str::from_utf8(&buf[pos..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    pos = buf.len();
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let valid = std::str::from_utf8(&buf[pos..pos + valid_len])
                            .expect("slice up to valid_up_to is valid UTF-8");
                        out.push_str(valid);
                        pos += valid_len;
                    }
                    match err.error_len() {
                        Some(bad_len) => {
                            out.push('\u{FFFD}');
                            pos += bad_len;
                        }
                        None => {
                            self.pending.extend_from_slice(&buf[pos..]);
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let pending = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&pending).into_owned()
    }
}

struct RecordingStoreInner {
    dir: Option<PathBuf>,
    records: VecDeque<RecordingRecord>,
    by_id: HashMap<String, RecordingRecord>,
    total_bytes: u64,
}

/// Persistent store managing `.cast` recording files, retention limits, and `index.jsonl`.
pub struct RecordingStore {
    inner: Mutex<RecordingStoreInner>,
    record_input: bool,
    max_file_bytes: u64,
    max_count: usize,
    max_total_bytes: u64,
}

impl RecordingStore {
    /// Opens a recording store backed by `dir` (or disabled when `dir` is `None`).
    ///
    /// Existing lines in `index.jsonl` whose `.cast` file is missing are ignored.
    pub fn open(dir: Option<PathBuf>, record_input: bool) -> Arc<Self> {
        Self::with_limits(
            dir,
            record_input,
            MAX_RECORDING_BYTES,
            MAX_RECORDINGS_COUNT,
            MAX_RECORDINGS_TOTAL_BYTES,
        )
    }

    /// Opens a recording store with custom size/retention limits (primarily for tests).
    pub fn with_limits(
        dir: Option<PathBuf>,
        record_input: bool,
        max_file_bytes: u64,
        max_count: usize,
        max_total_bytes: u64,
    ) -> Arc<Self> {
        let mut records = VecDeque::new();
        let mut by_id = HashMap::new();
        let mut total_bytes: u64 = 0;

        if let Some(ref d) = dir {
            // Best-effort directory creation at startup; Required policy refuses shells if creation fails later.
            let _ = create_private_dir(d);
            let index_path = d.join("index.jsonl");
            if let Ok(file) = File::open(&index_path) {
                let reader = BufReader::new(file);
                for line in reader.lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(rec) = serde_json::from_str::<RecordingRecord>(trimmed) else {
                        continue;
                    };
                    if !is_safe_recording_id(&rec.id) || rec.file != format!("{}.cast", rec.id) {
                        continue;
                    }
                    if !d.join(&rec.file).is_file() {
                        continue;
                    }
                    if let Some(prev) = by_id.insert(rec.id.clone(), rec.clone()) {
                        total_bytes = total_bytes.saturating_sub(prev.bytes);
                        records.retain(|r: &RecordingRecord| r.id != rec.id);
                    }
                    total_bytes = total_bytes.saturating_add(rec.bytes);
                    records.push_back(rec);
                }
            }
        }

        Arc::new(Self {
            inner: Mutex::new(RecordingStoreInner {
                dir,
                records,
                by_id,
                total_bytes,
            }),
            record_input,
            max_file_bytes,
            max_count,
            max_total_bytes,
        })
    }

    pub fn record_input_enabled(&self) -> bool {
        self.record_input
    }

    /// Starts a new `.cast` recording, creating `<shell_id>-<unix_ms>.cast` with `0600` permissions
    /// and spawning a background writer task off the WebSocket hot path.
    pub fn start_recording(
        self: &Arc<Self>,
        shell_id: &str,
        worker: &str,
        actor: &str,
        width: u16,
        height: u16,
    ) -> anyhow::Result<RecordingHandle> {
        if !is_safe_recording_id(shell_id) {
            bail!("unsafe shell id `{shell_id}`");
        }

        let dir = {
            let inner = self.inner.lock().expect("recording store lock poisoned");
            inner.dir.clone().ok_or_else(|| {
                anyhow::anyhow!("recording directory unavailable (no token store)")
            })?
        };

        create_private_dir(&dir)?;

        // Enforce retention on start of a new recording.
        {
            let mut inner = self.inner.lock().expect("recording store lock poisoned");
            self.prune_oldest_locked(&mut inner, 1);
        }

        let started_ms = now_ms();
        let id = format!("{shell_id}-{started_ms}");
        if !is_safe_recording_id(&id) {
            bail!("unsafe recording id `{id}`");
        }
        let file_name = format!("{id}.cast");
        let file_path = dir.join(&file_name);

        let mut file = open_new_private(&file_path)?;
        let header = CastHeader {
            version: 2,
            width,
            height,
            timestamp: started_ms / 1000,
            env: CastEnv {
                term: "xterm-256color",
            },
            title: format!("{worker} {shell_id}"),
        };
        let mut header_line =
            serde_json::to_string(&header).context("failed to serialize asciicast v2 header")?;
        header_line.push('\n');
        file.write_all(header_line.as_bytes()).with_context(|| {
            format!("failed to write recording header `{}`", file_path.display())
        })?;
        file.flush().with_context(|| {
            format!("failed to flush recording header `{}`", file_path.display())
        })?;

        let initial_bytes = header_line.len() as u64;
        let started_at = Instant::now();
        let dropped_events = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel(RECORDING_CHANNEL_BOUND);

        let meta = RecordingMeta {
            id: id.clone(),
            shell_id: shell_id.to_string(),
            worker: worker.to_string(),
            actor: actor.to_string(),
            started_ms,
            width,
            height,
            file: file_name,
            input_recorded: self.record_input,
        };

        let store = Arc::clone(self);
        let dropped_c = Arc::clone(&dropped_events);
        let max_file_bytes = self.max_file_bytes;
        tokio::spawn(async move {
            run_writer_task(
                store,
                meta,
                file,
                initial_bytes,
                started_at,
                dropped_c,
                max_file_bytes,
                rx,
            )
            .await;
        });

        Ok(RecordingHandle {
            id,
            tx: Some(tx),
            started_at,
            record_input: self.record_input,
            dropped_events,
        })
    }

    /// Lists finished recordings newest-first, optionally filtered by `worker`.
    pub fn list(&self, worker: Option<&str>, limit: usize) -> Vec<RecordingRecord> {
        let cap = if limit == 0 { 100 } else { limit.min(500) };
        let worker_filter = worker.map(str::trim).filter(|w| !w.is_empty());
        let inner = self.inner.lock().expect("recording store lock poisoned");
        let mut out: Vec<RecordingRecord> = inner
            .records
            .iter()
            .filter(|r| worker_filter.is_none_or(|w| r.worker == w))
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.started_ms
                .cmp(&a.started_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        out.truncate(cap);
        out
    }

    /// Reads the raw `.cast` bytes for `id`, rejecting any unsafe identifier.
    pub fn read_cast(&self, id: &str) -> Option<Vec<u8>> {
        if !is_safe_recording_id(id) {
            return None;
        }
        let path = {
            let inner = self.inner.lock().expect("recording store lock poisoned");
            let rec = inner.by_id.get(id)?;
            let dir = inner.dir.as_ref()?;
            dir.join(&rec.file)
        };
        std::fs::read(path).ok()
    }

    /// Returns a metadata record by ID if present.
    pub fn get(&self, id: &str) -> Option<RecordingRecord> {
        if !is_safe_recording_id(id) {
            return None;
        }
        self.inner
            .lock()
            .expect("recording store lock poisoned")
            .by_id
            .get(id)
            .cloned()
    }

    fn commit_finished(&self, rec: RecordingRecord) {
        let mut inner = self.inner.lock().expect("recording store lock poisoned");
        if let Some(ref dir) = inner.dir {
            let index_path = dir.join("index.jsonl");
            if let Ok(mut file) = open_append(&index_path)
                && let Ok(mut line) = serde_json::to_string(&rec)
            {
                line.push('\n');
                let _ = file.write_all(line.as_bytes());
                let _ = file.flush();
            }
        }
        if let Some(prev) = inner.by_id.insert(rec.id.clone(), rec.clone()) {
            inner.total_bytes = inner.total_bytes.saturating_sub(prev.bytes);
            inner.records.retain(|r| r.id != rec.id);
        }
        inner.total_bytes = inner.total_bytes.saturating_add(rec.bytes);
        inner.records.push_back(rec);
        self.prune_oldest_locked(&mut inner, 0);
    }

    fn prune_oldest_locked(&self, inner: &mut RecordingStoreInner, incoming_slots: usize) {
        let count_limit = self.max_count.saturating_sub(incoming_slots);
        loop {
            let over_count = self.max_count > 0 && inner.records.len() > count_limit;
            let over_bytes = if incoming_slots > 0 {
                inner.total_bytes >= self.max_total_bytes && !inner.records.is_empty()
            } else {
                inner.total_bytes > self.max_total_bytes && inner.records.len() > 1
            };
            if !over_count && !over_bytes {
                break;
            }
            let Some(oldest) = inner.records.pop_front() else {
                break;
            };
            inner.by_id.remove(&oldest.id);
            inner.total_bytes = inner.total_bytes.saturating_sub(oldest.bytes);
            if let Some(ref dir) = inner.dir {
                let _ = std::fs::remove_file(dir.join(&oldest.file));
            }
        }
    }
}

struct RecordingMeta {
    id: String,
    shell_id: String,
    worker: String,
    actor: String,
    started_ms: u64,
    width: u16,
    height: u16,
    file: String,
    input_recorded: bool,
}

enum RecordingEvent {
    Output {
        elapsed: f64,
        data: Vec<u8>,
    },
    Input {
        elapsed: f64,
        data: Vec<u8>,
    },
    Resize {
        elapsed: f64,
        cols: u16,
        rows: u16,
    },
    Finish {
        duration_ms: u64,
        reply: oneshot::Sender<RecordingRecord>,
    },
}

/// Non-blocking handle used by the WebSocket shell loop to feed events to the writer task.
pub struct RecordingHandle {
    id: String,
    tx: Option<mpsc::Sender<RecordingEvent>>,
    started_at: Instant,
    record_input: bool,
    dropped_events: Arc<AtomicU64>,
}

impl RecordingHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn dropped_events(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }

    pub fn record_output(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let Some(ref tx) = self.tx else {
            return;
        };
        let elapsed = round_elapsed(self.started_at.elapsed());
        if tx
            .try_send(RecordingEvent::Output {
                elapsed,
                data: data.to_vec(),
            })
            .is_err()
        {
            self.dropped_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_input(&self, data: &[u8]) {
        if !self.record_input || data.is_empty() {
            return;
        }
        let Some(ref tx) = self.tx else {
            return;
        };
        let elapsed = round_elapsed(self.started_at.elapsed());
        if tx
            .try_send(RecordingEvent::Input {
                elapsed,
                data: data.to_vec(),
            })
            .is_err()
        {
            self.dropped_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_resize(&self, cols: u16, rows: u16) {
        let Some(ref tx) = self.tx else {
            return;
        };
        let elapsed = round_elapsed(self.started_at.elapsed());
        if tx
            .try_send(RecordingEvent::Resize {
                elapsed,
                cols,
                rows,
            })
            .is_err()
        {
            self.dropped_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Signals completion, waits for the writer task to flush and append the index record,
    /// and returns the finished [`RecordingRecord`].
    pub async fn finish(mut self) -> Option<RecordingRecord> {
        let tx = self.tx.take()?;
        let duration_ms = self.started_at.elapsed().as_millis() as u64;
        let (reply_tx, reply_rx) = oneshot::channel();
        if tx
            .send(RecordingEvent::Finish {
                duration_ms,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return None;
        }
        reply_rx.await.ok()
    }
}

struct CastWriterState {
    writer: BufWriter<File>,
    bytes_written: u64,
    max_file_bytes: u64,
    truncated: bool,
    dirty: bool,
    out_decoder: Utf8ChunkDecoder,
    in_decoder: Utf8ChunkDecoder,
}

impl CastWriterState {
    fn write_event(&mut self, elapsed: f64, kind: &str, text: &str) {
        if self.truncated || text.is_empty() {
            return;
        }
        let Some(line) = format_event_line(elapsed, kind, text) else {
            return;
        };
        let Some(marker) = format_event_line(elapsed, "o", TRUNCATED_MARKER) else {
            return;
        };
        let needed = (line.len() as u64).saturating_add(marker.len() as u64);
        if self.bytes_written.saturating_add(needed) > self.max_file_bytes {
            self.truncated = true;
            if self.bytes_written.saturating_add(marker.len() as u64) <= self.max_file_bytes
                && self.writer.write_all(marker.as_bytes()).is_ok()
            {
                self.bytes_written = self.bytes_written.saturating_add(marker.len() as u64);
                self.dirty = true;
            }
            return;
        }
        if self.writer.write_all(line.as_bytes()).is_ok() {
            self.bytes_written = self.bytes_written.saturating_add(line.len() as u64);
            self.dirty = true;
        }
    }

    fn flush_decoders(&mut self, elapsed: f64) {
        let out_tail = self.out_decoder.finish();
        if !out_tail.is_empty() {
            self.write_event(elapsed, "o", &out_tail);
        }
        let in_tail = self.in_decoder.finish();
        if !in_tail.is_empty() {
            self.write_event(elapsed, "i", &in_tail);
        }
    }

    fn flush(&mut self) {
        if self.dirty {
            let _ = self.writer.flush();
            self.dirty = false;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_writer_task(
    store: Arc<RecordingStore>,
    meta: RecordingMeta,
    file: File,
    initial_bytes: u64,
    started_at: Instant,
    dropped_events: Arc<AtomicU64>,
    max_file_bytes: u64,
    mut rx: mpsc::Receiver<RecordingEvent>,
) {
    let mut state = CastWriterState {
        writer: BufWriter::new(file),
        bytes_written: initial_bytes,
        max_file_bytes,
        truncated: false,
        dirty: false,
        out_decoder: Utf8ChunkDecoder::new(),
        in_decoder: Utf8ChunkDecoder::new(),
    };

    let mut flush_tick = tokio::time::interval(RECORDING_FLUSH_INTERVAL);
    flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so we flush at most every 200 ms.
    flush_tick.tick().await;

    let mut finish_reply: Option<(u64, oneshot::Sender<RecordingRecord>)> = None;

    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Some(RecordingEvent::Output { elapsed, data }) => {
                        let text = state.out_decoder.push(&data);
                        state.write_event(elapsed, "o", &text);
                    }
                    Some(RecordingEvent::Input { elapsed, data }) => {
                        let text = state.in_decoder.push(&data);
                        state.write_event(elapsed, "i", &text);
                    }
                    Some(RecordingEvent::Resize { elapsed, cols, rows }) => {
                        let size = format!("{cols}x{rows}");
                        state.write_event(elapsed, "r", &size);
                    }
                    Some(RecordingEvent::Finish { duration_ms, reply }) => {
                        finish_reply = Some((duration_ms, reply));
                        break;
                    }
                    None => break,
                }
            }
            _ = flush_tick.tick() => {
                state.flush();
            }
        }
    }

    let elapsed = round_elapsed(started_at.elapsed());
    state.flush_decoders(elapsed);
    let _ = state.writer.flush();

    let duration_ms = finish_reply
        .as_ref()
        .map(|(d, _)| *d)
        .unwrap_or_else(|| started_at.elapsed().as_millis() as u64);

    let rec = RecordingRecord {
        id: meta.id,
        shell_id: meta.shell_id,
        worker: meta.worker,
        actor: meta.actor,
        started_ms: meta.started_ms,
        duration_ms,
        bytes: state.bytes_written,
        width: meta.width,
        height: meta.height,
        file: meta.file,
        truncated: state.truncated,
        input_recorded: meta.input_recorded,
        dropped_events: dropped_events.load(Ordering::Relaxed),
    };
    drop(state);

    store.commit_finished(rec.clone());
    if let Some((_, reply)) = finish_reply {
        let _ = reply.send(rec);
    }
}

fn format_event_line(elapsed: f64, kind: &str, text: &str) -> Option<String> {
    let mut line = serde_json::to_string(&(elapsed, kind, text)).ok()?;
    line.push('\n');
    Some(line)
}

fn round_elapsed(d: Duration) -> f64 {
    ((d.as_secs_f64() * 1_000_000.0).round()) / 1_000_000.0
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("failed to create `{}`: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| anyhow::anyhow!("failed to set mode 0700 on `{}`: {e}", dir.display()))?;
    }
    Ok(())
}

fn open_new_private(path: &Path) -> anyhow::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|e| anyhow::anyhow!("failed to create `{}`: {e}", path.display()))
}

fn open_append(path: &Path) -> anyhow::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|e| anyhow::anyhow!("failed to open `{}`: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn utf8_chunk_decoder_handles_split_multibyte_and_invalid_bytes() {
        let mut dec = Utf8ChunkDecoder::new();
        // 🦀 = F0 9F A6 80; € = E2 82 AC
        let mut out = dec.push(b"hi \xF0\x9F");
        assert_eq!(out, "hi ");
        out.push_str(&dec.push(b"\xA6\x80 \xE2"));
        assert_eq!(out, "hi \u{1F980} ");
        out.push_str(&dec.push(b"\x82\xAC!"));
        assert_eq!(out, "hi \u{1F980} \u{20AC}!");

        // Invalid byte in the middle and truncated sequence interrupted by ASCII.
        assert_eq!(dec.push(b"a\xFFb"), "a\u{FFFD}b");
        assert_eq!(dec.push(b"\xE2\x82"), "");
        assert_eq!(dec.push(b"x"), "\u{FFFD}x");
        assert_eq!(dec.finish(), "");

        // Trailing incomplete sequence flushed on finish.
        assert_eq!(dec.push(b"ok\xF0\x9F"), "ok");
        assert_eq!(dec.finish(), "\u{FFFD}");
    }

    #[test]
    fn unsafe_recording_ids_are_rejected() {
        for bad in [
            "",
            ".",
            "..",
            "../secret",
            "..%2fsecret",
            "..%2Fsecret",
            "a/b",
            "a\\b",
            "rec.cast",
            "rec name",
        ] {
            assert!(!is_safe_recording_id(bad), "expected unsafe id: {bad:?}");
        }
        assert!(is_safe_recording_id("s-1700000000000-1700000000001"));
        assert!(is_safe_recording_id("s_1-123"));

        let store = RecordingStore::open(None, false);
        assert!(store.read_cast("../secret").is_none());
        assert!(store.read_cast("..%2fsecret").is_none());
    }

    #[tokio::test]
    async fn writes_header_events_omits_input_by_default_and_reloads_index() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recordings");
        let rec_id;
        {
            let store = RecordingStore::open(Some(rec_dir.clone()), false);
            let handle = store
                .start_recording("s-1", "worker-a", "admin", 120, 40)
                .unwrap();
            rec_id = handle.id().to_string();
            handle.record_input(b"secret-password\n");
            handle.record_output(b"hello \xF0\x9F");
            handle.record_output(b"\xA6\x80\r\n");
            handle.record_resize(100, 30);
            let rec = handle.finish().await.expect("finished record");
            assert_eq!(rec.id, rec_id);
            assert_eq!(rec.shell_id, "s-1");
            assert_eq!(rec.worker, "worker-a");
            assert_eq!(rec.actor, "admin");
            assert_eq!(rec.width, 120);
            assert_eq!(rec.height, 40);
            assert!(!rec.truncated);
            assert!(!rec.input_recorded);
            assert_eq!(rec.dropped_events, 0);

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir_mode = std::fs::metadata(&rec_dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(dir_mode, 0o700);
                let cast_mode = std::fs::metadata(rec_dir.join(&rec.file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(cast_mode, 0o600);
            }
        }

        let raw = std::fs::read_to_string(rec_dir.join(format!("{rec_id}.cast"))).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 4, "header + 2 output events + resize: {raw}");

        let header: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 120);
        assert_eq!(header["height"], 40);
        assert!(header["timestamp"].as_u64().is_some());
        assert_eq!(header["env"]["TERM"], "xterm-256color");
        assert_eq!(header["title"], "worker-a s-1");

        let ev1: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(ev1[1], "o");
        assert_eq!(ev1[2], "hello ");
        let ev2: Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(ev2[1], "o");
        assert_eq!(ev2[2], "\u{1F980}\r\n");
        let ev3: Value = serde_json::from_str(lines[3]).unwrap();
        assert_eq!(ev3[1], "r");
        assert_eq!(ev3[2], "100x30");
        assert!(!raw.contains("secret-password"));

        // Reload from index.jsonl; missing files are ignored.
        std::fs::OpenOptions::new()
            .append(true)
            .open(rec_dir.join("index.jsonl"))
            .unwrap()
            .write_all(
                br#"{"id":"s-gone-1","shell_id":"s-gone","worker":"w","actor":"a","started_ms":1,"duration_ms":1,"bytes":10,"width":80,"height":24,"file":"s-gone-1.cast","truncated":false,"input_recorded":false}"#,
            )
            .unwrap();
        let reloaded = RecordingStore::open(Some(rec_dir), false);
        let list = reloaded.list(None, 50);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, rec_id);
        assert!(reloaded.read_cast(&rec_id).is_some());
    }

    #[tokio::test]
    async fn records_input_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recordings");
        let store = RecordingStore::open(Some(rec_dir.clone()), true);
        let handle = store
            .start_recording("s-in", "worker-a", "admin", 80, 24)
            .unwrap();
        handle.record_input(b"ls -la\n");
        let rec = handle.finish().await.unwrap();
        assert!(rec.input_recorded);
        let raw = String::from_utf8(store.read_cast(&rec.id).unwrap()).unwrap();
        assert!(raw.contains("\"i\""));
        assert!(raw.contains("ls -la\\n"));
    }

    #[tokio::test]
    async fn truncates_file_at_size_cap_with_marker() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recordings");
        let store =
            RecordingStore::with_limits(Some(rec_dir.clone()), false, 320, 500, 1024 * 1024);
        let handle = store
            .start_recording("s-cap", "worker-a", "admin", 80, 24)
            .unwrap();
        handle.record_output(b"first-line\n");
        handle.record_output(&vec![b'x'; 500]);
        handle.record_output(b"after-cap\n");
        let rec = handle.finish().await.unwrap();
        assert!(rec.truncated);
        assert!(rec.bytes <= 320, "bytes={} exceeded cap", rec.bytes);
        let raw = String::from_utf8(store.read_cast(&rec.id).unwrap()).unwrap();
        assert!(raw.contains("first-line\\n"));
        assert!(raw.contains("[recording truncated]"));
        assert!(!raw.contains("after-cap"));
    }

    #[tokio::test]
    async fn retention_deletes_oldest_by_count_and_total_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recordings");

        // Count limit = 2.
        let store = RecordingStore::with_limits(Some(rec_dir.clone()), false, 4096, 2, 1024 * 1024);
        let mut ids = Vec::new();
        for i in 1..=3 {
            let h = store
                .start_recording(&format!("s-{i}"), "w1", "admin", 80, 24)
                .unwrap();
            h.record_output(format!("out-{i}\n").as_bytes());
            let rec = h.finish().await.unwrap();
            ids.push(rec.id);
        }
        assert!(!rec_dir.join(format!("{}.cast", ids[0])).exists());
        assert!(rec_dir.join(format!("{}.cast", ids[1])).exists());
        assert!(rec_dir.join(format!("{}.cast", ids[2])).exists());
        let listed = store.list(None, 10);
        assert_eq!(listed.len(), 2);

        // Byte limit: cap total bytes small enough that starting a 3rd recording prunes oldest.
        let b1 = listed[0].bytes;
        let b2 = listed[1].bytes;
        let small_store =
            RecordingStore::with_limits(Some(rec_dir.clone()), false, 4096, 500, b1 + b2 - 1);
        assert_eq!(small_store.list(None, 10).len(), 2);
        let h4 = small_store
            .start_recording("s-4", "w1", "admin", 80, 24)
            .unwrap();
        h4.record_output(b"out-4\n");
        let r4 = h4.finish().await.unwrap();
        assert!(small_store.read_cast(&ids[1]).is_none());
        assert!(small_store.read_cast(&r4.id).is_some());
    }
}
