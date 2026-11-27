//! Persistent fleet task history (F12).
//!
//! Every prompt / exec / tool task started through the fleet (ctl RPC or admin panel) is kept
//! as a [`TaskRecord`]. Records are appended to `tasks.jsonl` (next to `tokens.json`) as full
//! snapshots: a `running` line when the task starts and a final line when it ends; on load the
//! last line per id wins. The file is size-rotated (`tasks.jsonl.1` .. `.N`). The full output of
//! a task is written to `tasks/<id>.log`, capped at [`TASK_OUTPUT_MAX_BYTES`]; output files of
//! records evicted from memory are deleted.
//!
//! On open, records still marked `running` (the server died mid-task) are finalized as
//! `aborted` with error `aborted (server restart)` (F24, partial).

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Rotate `tasks.jsonl` when it would exceed this size.
pub const TASK_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Rotated history files kept.
pub const TASK_LOG_KEEP_FILES: usize = 3;
/// Records kept in memory (and queryable).
pub const TASK_HISTORY_CAPACITY: usize = 5000;
/// Full-output cap per task file.
pub const TASK_OUTPUT_MAX_BYTES: u64 = 1024 * 1024;
/// Characters kept in `text` (prompt / command) and `summary`.
pub const TASK_TEXT_MAX_CHARS: usize = 4000;
pub const TASK_SUMMARY_MAX_CHARS: usize = 2000;
/// Per-worker results kept per record.
pub const TASK_MAX_WORKER_RESULTS: usize = 512;

pub const ABORTED_BY_RESTART: &str = "aborted (server restart)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Prompt,
    Exec,
    Tool,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Exec => "exec",
            Self::Tool => "tool",
        }
    }
}

/// Who started the task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskActor {
    /// `ctl` or `admin`.
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}

impl TaskActor {
    pub fn from_audit(channel: impl Into<String>, actor: &crate::fleet::audit::AuditActor) -> Self {
        Self {
            channel: channel.into(),
            token_id: actor.token_id.clone(),
            token_name: actor.token_name.clone(),
            peer: actor.peer.clone(),
        }
    }
}

/// Outcome on one worker (exec / tool fan-out).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTaskResult {
    pub worker: String,
    pub status: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub duration_ms: u64,
    /// Truncated output summary.
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub kind: TaskKind,
    pub actor: TaskActor,
    pub selector: String,
    #[serde(default)]
    pub workers: Vec<String>,
    /// Prompt text, exec command, or tool name + arguments (truncated).
    pub text: String,
    /// Non-secret request parameters needed for re-run (backend/model/reasoning/cwd/timeouts,
    /// tool `name` and `arguments`, ...).
    #[serde(default)]
    pub params: Value,
    /// `running`, `ok`, `failed`, `partial`, `cancelled`, `timeout`, `error`, `aborted`.
    pub status: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    pub started_ms: u64,
    #[serde(default)]
    pub finished_ms: Option<u64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub results: Vec<WorkerTaskResult>,
    /// Bytes of full output stored in the output file (after the cap).
    #[serde(default)]
    pub output_bytes: u64,
    #[serde(default)]
    pub output_truncated: bool,
    /// Id of the task this one re-ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerun_of: Option<String>,
}

impl TaskRecord {
    /// New `running` record.
    pub fn start(
        id: impl Into<String>,
        kind: TaskKind,
        actor: TaskActor,
        selector: impl Into<String>,
        text: &str,
        params: Value,
    ) -> Self {
        Self {
            id: id.into(),
            kind,
            actor,
            selector: selector.into(),
            workers: Vec::new(),
            text: truncate_chars(text, TASK_TEXT_MAX_CHARS),
            params,
            status: "running".to_string(),
            exit_code: None,
            stop_reason: None,
            error: None,
            started_ms: now_ms(),
            finished_ms: None,
            duration_ms: None,
            summary: String::new(),
            results: Vec::new(),
            output_bytes: 0,
            output_truncated: false,
            rerun_of: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.status == "running"
    }
}

/// Filters for [`TaskHistory::query`]. Results are newest first.
#[derive(Debug, Clone, Default)]
pub struct TaskQuery {
    pub kind: Option<TaskKind>,
    pub status: Option<String>,
    pub worker: Option<String>,
    /// Case-insensitive substring of `text`, `selector`, `id` or actor token name.
    pub contains: Option<String>,
    /// Only records started strictly before this timestamp (paging cursor).
    pub before_ms: Option<u64>,
    pub limit: usize,
}

struct Sink {
    path: PathBuf,
    out_dir: PathBuf,
    file: Option<File>,
    size: u64,
    max_bytes: u64,
    keep_files: usize,
}

struct Inner {
    /// Ids in start order (oldest first).
    order: VecDeque<String>,
    records: HashMap<String, TaskRecord>,
    sink: Option<Sink>,
    write_errors: u64,
    capacity: usize,
}

/// Task history store; see the module docs.
pub struct TaskHistory {
    inner: Mutex<Inner>,
    aborted_on_open: usize,
}

impl std::fmt::Debug for TaskHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskHistory").finish_non_exhaustive()
    }
}

impl TaskHistory {
    /// In-memory history (tests, or no token store configured).
    pub fn memory() -> Self {
        Self {
            inner: Mutex::new(Inner {
                order: VecDeque::new(),
                records: HashMap::new(),
                sink: None,
                write_errors: 0,
                capacity: TASK_HISTORY_CAPACITY,
            }),
            aborted_on_open: 0,
        }
    }

    /// Opens (or creates) `path` with default limits; finalizes tasks left `running`.
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        Self::open_with(
            path,
            TASK_LOG_MAX_BYTES,
            TASK_LOG_KEEP_FILES,
            TASK_HISTORY_CAPACITY,
        )
    }

    pub fn open_with(
        path: impl Into<PathBuf>,
        max_bytes: u64,
        keep_files: usize,
        capacity: usize,
    ) -> anyhow::Result<Self> {
        let path = path.into();
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&dir).map_err(|e| {
            anyhow::anyhow!("failed to create task history dir `{}`: {e}", dir.display())
        })?;
        let out_dir = dir.join("tasks");
        create_private_dir(&out_dir)?;

        let capacity = capacity.max(1);
        let mut order = VecDeque::new();
        let mut records: HashMap<String, TaskRecord> = HashMap::new();
        let mut files: Vec<PathBuf> = (1..=keep_files)
            .rev()
            .map(|n| rotated_path(&path, n))
            .collect();
        files.push(path.clone());
        for f in &files {
            let Ok(file) = File::open(f) else {
                continue;
            };
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                let Ok(rec) = serde_json::from_str::<TaskRecord>(&line) else {
                    continue;
                };
                if !records.contains_key(&rec.id) {
                    order.push_back(rec.id.clone());
                }
                records.insert(rec.id.clone(), rec);
            }
        }
        while order.len() > capacity {
            if let Some(old) = order.pop_front() {
                records.remove(&old);
            }
        }

        let file = open_append(&path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut history = Self {
            inner: Mutex::new(Inner {
                order,
                records,
                sink: Some(Sink {
                    path,
                    out_dir,
                    file: Some(file),
                    size,
                    max_bytes: max_bytes.max(1024),
                    keep_files,
                }),
                write_errors: 0,
                capacity,
            }),
            aborted_on_open: 0,
        };
        history.aborted_on_open = history.abort_running(ABORTED_BY_RESTART);
        history.prune_output_files();
        Ok(history)
    }

    /// Number of leftover `running` tasks finalized as `aborted` when this store was opened.
    pub fn aborted_on_open(&self) -> usize {
        self.aborted_on_open
    }

    /// Marks every `running` record as `aborted` with `reason`. Returns how many changed.
    pub fn abort_running(&self, reason: &str) -> usize {
        let mut inner = self.lock();
        let ids: Vec<String> = inner
            .records
            .values()
            .filter(|r| r.is_running())
            .map(|r| r.id.clone())
            .collect();
        let now = now_ms();
        for id in &ids {
            if let Some(rec) = inner.records.get_mut(id) {
                rec.status = "aborted".to_string();
                rec.error = Some(reason.to_string());
                rec.finished_ms = Some(now);
                rec.duration_ms = Some(now.saturating_sub(rec.started_ms));
                let snapshot = rec.clone();
                inner.persist(&snapshot);
            }
        }
        ids.len()
    }

    /// Stores a new record (usually `running`).
    pub fn insert(&self, rec: TaskRecord) {
        let mut inner = self.lock();
        if !inner.records.contains_key(&rec.id) {
            inner.order.push_back(rec.id.clone());
        }
        inner.persist(&rec);
        inner.records.insert(rec.id.clone(), rec);
        inner.evict();
    }

    /// Applies `f` to the record `id` and persists the new snapshot. `false` if unknown.
    pub fn update(&self, id: &str, f: impl FnOnce(&mut TaskRecord)) -> bool {
        let mut inner = self.lock();
        let Some(rec) = inner.records.get_mut(id) else {
            return false;
        };
        f(rec);
        if rec.results.len() > TASK_MAX_WORKER_RESULTS {
            rec.results.truncate(TASK_MAX_WORKER_RESULTS);
        }
        rec.summary = truncate_chars(&rec.summary, TASK_SUMMARY_MAX_CHARS);
        let snapshot = rec.clone();
        inner.persist(&snapshot);
        true
    }

    /// Finalizes `id` with `status` (sets `finished_ms`/`duration_ms`).
    pub fn finish(&self, id: &str, status: &str, f: impl FnOnce(&mut TaskRecord)) -> bool {
        let now = now_ms();
        self.update(id, |rec| {
            rec.status = status.to_string();
            rec.finished_ms = Some(now);
            rec.duration_ms = Some(now.saturating_sub(rec.started_ms));
            f(rec);
        })
    }

    /// Appends raw output to the task's output file (capped). No-op for in-memory history.
    pub fn append_output(&self, id: &str, data: &[u8]) {
        let mut inner = self.lock();
        let Some(out_dir) = inner.sink.as_ref().map(|s| s.out_dir.clone()) else {
            if let Some(rec) = inner.records.get_mut(id) {
                let room = TASK_OUTPUT_MAX_BYTES.saturating_sub(rec.output_bytes);
                let take = (data.len() as u64).min(room);
                rec.output_bytes += take;
                rec.output_truncated |= take < data.len() as u64;
            }
            return;
        };
        let Some(rec) = inner.records.get_mut(id) else {
            return;
        };
        let room = TASK_OUTPUT_MAX_BYTES.saturating_sub(rec.output_bytes);
        let take = (data.len() as u64).min(room) as usize;
        if take < data.len() {
            rec.output_truncated = true;
        }
        if take == 0 {
            return;
        }
        let Some(path) = output_path(&out_dir, id) else {
            return;
        };
        let res = open_append(&path).and_then(|mut f| {
            f.write_all(&data[..take])
                .map_err(|e| anyhow::anyhow!("write task output: {e}"))
        });
        match res {
            Ok(()) => rec.output_bytes += take as u64,
            Err(_) => inner.write_errors += 1,
        }
    }

    /// Reads the stored full output of `id` (`None` if there is none).
    pub fn read_output(&self, id: &str) -> Option<Vec<u8>> {
        let inner = self.lock();
        inner.records.get(id)?;
        let out_dir = inner.sink.as_ref()?.out_dir.clone();
        drop(inner);
        std::fs::read(output_path(&out_dir, id)?).ok()
    }

    pub fn get(&self, id: &str) -> Option<TaskRecord> {
        self.lock().records.get(id).cloned()
    }

    /// Newest-first records matching `q` (`limit` clamped to 1..=500, default 100).
    pub fn query(&self, q: &TaskQuery) -> Vec<TaskRecord> {
        let limit = if q.limit == 0 { 100 } else { q.limit.min(500) };
        let needle = q.contains.as_ref().map(|s| s.to_lowercase());
        let inner = self.lock();
        let mut out: Vec<&TaskRecord> = inner
            .records
            .values()
            .filter(|r| q.kind.is_none_or(|k| r.kind == k))
            .filter(|r| q.status.as_deref().is_none_or(|s| r.status == s))
            .filter(|r| {
                q.worker
                    .as_deref()
                    .is_none_or(|w| r.workers.iter().any(|x| x == w))
            })
            .filter(|r| q.before_ms.is_none_or(|b| r.started_ms < b))
            .filter(|r| {
                needle.as_deref().is_none_or(|n| {
                    r.text.to_lowercase().contains(n)
                        || r.selector.to_lowercase().contains(n)
                        || r.id.to_lowercase().contains(n)
                        || r.actor
                            .token_name
                            .as_deref()
                            .is_some_and(|t| t.to_lowercase().contains(n))
                })
            })
            .collect();
        out.sort_by(|a, b| b.started_ms.cmp(&a.started_ms).then(b.id.cmp(&a.id)));
        out.into_iter().take(limit).cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.lock().records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn write_errors(&self) -> u64 {
        self.lock().write_errors
    }

    /// Deletes output files whose record is no longer kept.
    fn prune_output_files(&self) {
        let inner = self.lock();
        let Some(out_dir) = inner.sink.as_ref().map(|s| s.out_dir.clone()) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&out_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".log")) else {
                continue;
            };
            if !inner.records.contains_key(id) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("task history lock poisoned")
    }
}

impl Inner {
    fn persist(&mut self, rec: &TaskRecord) {
        if let Some(sink) = self.sink.as_mut()
            && sink.write(rec).is_err()
        {
            self.write_errors += 1;
        }
    }

    fn evict(&mut self) {
        while self.order.len() > self.capacity {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.records.remove(&old);
            if let Some(sink) = self.sink.as_ref()
                && let Some(p) = output_path(&sink.out_dir, &old)
            {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

impl Sink {
    fn write(&mut self, rec: &TaskRecord) -> std::io::Result<()> {
        let mut line = serde_json::to_string(rec).map_err(std::io::Error::other)?;
        line.push('\n');
        if self.size > 0 && self.size + line.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        if self.file.is_none() {
            self.file = Some(open_append(&self.path).map_err(std::io::Error::other)?);
            self.size = 0;
        }
        let file = self.file.as_mut().expect("file opened above");
        file.write_all(line.as_bytes())?;
        file.flush()?;
        self.size += line.len() as u64;
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.file = None;
        if self.keep_files == 0 {
            std::fs::remove_file(&self.path)?;
        } else {
            let _ = std::fs::remove_file(rotated_path(&self.path, self.keep_files));
            for i in (1..self.keep_files).rev() {
                let from = rotated_path(&self.path, i);
                if from.exists() {
                    std::fs::rename(&from, rotated_path(&self.path, i + 1))?;
                }
            }
            std::fs::rename(&self.path, rotated_path(&self.path, 1))?;
        }
        self.file = Some(open_append(&self.path).map_err(std::io::Error::other)?);
        self.size = 0;
        Ok(())
    }
}

/// Output file of task `id`; `None` for ids that are not safe file names.
fn output_path(out_dir: &Path, id: &str) -> Option<PathBuf> {
    let safe = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    safe.then(|| out_dir.join(format!("{id}.log")))
}

fn rotated_path(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("failed to create `{}`: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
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

/// Truncates to `max` chars, appending a marker with the omitted count.
pub fn truncate_chars(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max).collect();
    format!("{kept}… (+{} chars)", count - max)
}

/// Head + tail summary of a (possibly long) output.
pub fn summarize_output(s: &str) -> String {
    let count = s.chars().count();
    if count <= TASK_SUMMARY_MAX_CHARS {
        return s.to_string();
    }
    let half = TASK_SUMMARY_MAX_CHARS / 2;
    let head: String = s.chars().take(half).collect();
    let tail: String = s.chars().skip(count - half).collect();
    format!("{head}\n… [{} chars omitted] …\n{tail}", count - 2 * half)
}

/// Appends `chunk` to `buf`, keeping at most the trailing `max_chars` characters.
pub fn push_tail_chars(buf: &mut String, chunk: &str, max_chars: usize) {
    if max_chars == 0 || chunk.is_empty() {
        return;
    }
    buf.push_str(chunk);
    let count = buf.chars().count();
    if count > max_chars
        && let Some((idx, _)) = buf.char_indices().nth(count - max_chars)
    {
        buf.drain(..idx);
    }
}

/// Maps a prompt task's `(stop_reason, error)` to its stored `TaskRecord.status`.
pub fn prompt_task_status(stop_reason: Option<&str>, error: Option<&str>) -> &'static str {
    match stop_reason {
        Some("end_turn") if error.is_none() => "ok",
        None if error.is_none() => "ok",
        Some("cancelled") => "cancelled",
        Some("timeout") => "timeout",
        _ => "error",
    }
}

/// Extracts agent text from either a raw fleet event (`type == "agent"`) or a normalized admin
/// worker event (`kind == "agent"`).
pub fn extract_agent_text(ev: &Value) -> Option<&str> {
    let ty = ev
        .get("type")
        .or_else(|| ev.get("kind"))
        .and_then(Value::as_str);
    if ty == Some("agent") {
        ev.get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    } else {
        None
    }
}

/// Non-secret prompt parameters persisted on `TaskRecord.params` for inspection and rerun.
pub fn prompt_params_json(
    backend: Option<&str>,
    model: Option<&str>,
    reasoning: Option<&str>,
    timeout_secs: u64,
    show_thoughts: bool,
    resume_session: Option<&str>,
) -> Value {
    let mut obj = serde_json::json!({
        "backend": backend,
        "model": model,
        "reasoning": reasoning,
        "timeout_secs": timeout_secs,
        "show_thoughts": show_thoughts,
    });
    if let Some(sid) = resume_session
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("resume_session".to_string(), Value::String(sid.to_string()));
    }
    obj
}

/// Bounded in-memory byte buffer retaining at most `cap_per_side` head bytes and `cap_per_side`
/// tail bytes for building [`summarize_output`] without holding unbounded streamed output in RAM.
pub struct HeadTailBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    cap: usize,
    dropped: usize,
}

impl HeadTailBuffer {
    pub fn new(cap_per_side: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            cap: cap_per_side,
            dropped: 0,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() || self.cap == 0 {
            return;
        }
        let head_room = self.cap.saturating_sub(self.head.len());
        let to_head = chunk.len().min(head_room);
        if to_head > 0 {
            self.head.extend_from_slice(&chunk[..to_head]);
        }
        let rest = &chunk[to_head..];
        if rest.is_empty() {
            return;
        }
        if rest.len() >= self.cap {
            self.dropped = self
                .dropped
                .saturating_add(self.tail.len())
                .saturating_add(rest.len() - self.cap);
            self.tail.clear();
            self.tail.extend(&rest[rest.len() - self.cap..]);
        } else {
            let overflow = self
                .tail
                .len()
                .saturating_add(rest.len())
                .saturating_sub(self.cap);
            if overflow > 0 {
                self.tail.drain(..overflow);
                self.dropped = self.dropped.saturating_add(overflow);
            }
            self.tail.extend(rest);
        }
    }

    pub fn to_summary(&self) -> String {
        if self.dropped == 0 {
            let mut all = Vec::with_capacity(self.head.len() + self.tail.len());
            all.extend_from_slice(&self.head);
            all.extend(self.tail.iter().copied());
            let s = String::from_utf8_lossy(&all);
            return summarize_output(&s);
        }
        let head_s = String::from_utf8_lossy(&self.head);
        let tail_bytes: Vec<u8> = self.tail.iter().copied().collect();
        let tail_s = String::from_utf8_lossy(&tail_bytes);
        let combined = format!("{head_s}\n… [{} bytes omitted] …\n{tail_s}", self.dropped);
        summarize_output(&combined)
    }
}

/// Default history path next to the token store: `<dir of tokens.json>/tasks.jsonl`.
pub fn default_task_history_path_for(token_store: &Path) -> PathBuf {
    token_store
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("tasks.jsonl"))
        .unwrap_or_else(|| PathBuf::from("tasks.jsonl"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn actor() -> TaskActor {
        TaskActor {
            channel: "admin".to_string(),
            token_name: Some("ops".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn persists_last_state_and_aborts_running_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.jsonl");
        {
            let h = TaskHistory::open(&path).unwrap();
            h.insert(TaskRecord::start(
                "t-1",
                TaskKind::Exec,
                actor(),
                "all",
                "uname -a",
                json!({}),
            ));
            h.finish("t-1", "ok", |r| r.exit_code = Some(0));
            h.insert(TaskRecord::start(
                "t-2",
                TaskKind::Prompt,
                actor(),
                "w1",
                "hello",
                json!({}),
            ));
            h.append_output("t-1", b"Linux\n");
            assert_eq!(h.read_output("t-1").unwrap(), b"Linux\n");
        }
        let h = TaskHistory::open(&path).unwrap();
        assert_eq!(h.aborted_on_open(), 1);
        assert_eq!(h.len(), 2);
        let t1 = h.get("t-1").unwrap();
        assert_eq!(t1.status, "ok");
        assert_eq!(t1.exit_code, Some(0));
        let t2 = h.get("t-2").unwrap();
        assert_eq!(t2.status, "aborted");
        assert_eq!(t2.error.as_deref(), Some(ABORTED_BY_RESTART));
        // Reopening again keeps the aborted state (no double processing).
        drop(h);
        let h = TaskHistory::open(&path).unwrap();
        assert_eq!(h.aborted_on_open(), 0);
        assert_eq!(h.get("t-2").unwrap().status, "aborted");
    }

    #[test]
    fn query_filters_and_pages_newest_first() {
        let h = TaskHistory::memory();
        for i in 0..10u64 {
            let mut rec = TaskRecord::start(
                format!("t-{i}"),
                if i % 2 == 0 {
                    TaskKind::Exec
                } else {
                    TaskKind::Prompt
                },
                actor(),
                "all",
                &format!("cmd {i}"),
                json!({}),
            );
            rec.started_ms = 1000 + i;
            rec.workers = vec![format!("w{}", i % 3)];
            h.insert(rec);
        }
        let all = h.query(&TaskQuery::default());
        assert_eq!(all.len(), 10);
        assert_eq!(all[0].id, "t-9");
        let execs = h.query(&TaskQuery {
            kind: Some(TaskKind::Exec),
            ..Default::default()
        });
        assert_eq!(execs.len(), 5);
        let page = h.query(&TaskQuery {
            before_ms: Some(1005),
            limit: 2,
            ..Default::default()
        });
        assert_eq!(
            page.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["t-4", "t-3"]
        );
        let w1 = h.query(&TaskQuery {
            worker: Some("w1".into()),
            ..Default::default()
        });
        assert!(w1.iter().all(|r| r.workers == ["w1"]));
        let q = h.query(&TaskQuery {
            contains: Some("CMD 7".into()),
            ..Default::default()
        });
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn output_is_capped_and_eviction_removes_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.jsonl");
        let h = TaskHistory::open_with(&path, TASK_LOG_MAX_BYTES, 2, 2).unwrap();
        h.insert(TaskRecord::start(
            "t-a",
            TaskKind::Exec,
            actor(),
            "all",
            "x",
            json!({}),
        ));
        let big = vec![b'x'; (TASK_OUTPUT_MAX_BYTES as usize) + 10];
        h.append_output("t-a", &big);
        let rec = h.get("t-a").unwrap();
        assert_eq!(rec.output_bytes, TASK_OUTPUT_MAX_BYTES);
        assert!(rec.output_truncated);
        let file = dir.path().join("tasks").join("t-a.log");
        assert!(file.exists());
        for id in ["t-b", "t-c"] {
            h.insert(TaskRecord::start(
                id,
                TaskKind::Exec,
                actor(),
                "all",
                "x",
                json!({}),
            ));
        }
        assert!(h.get("t-a").is_none());
        assert!(!file.exists());
    }

    #[test]
    fn rotation_keeps_records_loadable_and_unsafe_ids_get_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.jsonl");
        {
            let h = TaskHistory::open_with(&path, 1024, 3, 100).unwrap();
            for i in 0..20 {
                h.insert(TaskRecord::start(
                    format!("t-{i}"),
                    TaskKind::Exec,
                    actor(),
                    "all",
                    &"y".repeat(100),
                    json!({}),
                ));
                h.finish(&format!("t-{i}"), "ok", |_| {});
            }
            h.insert(TaskRecord::start(
                "../evil",
                TaskKind::Exec,
                actor(),
                "all",
                "x",
                json!({}),
            ));
            h.append_output("../evil", b"nope");
            assert!(h.read_output("../evil").is_none());
        }
        assert!(rotated_path(&path, 1).exists());
        let h = TaskHistory::open_with(&path, 1024, 3, 100).unwrap();
        assert!(h.get("t-19").is_some_and(|r| r.status == "ok"));
        assert!(!dir.path().join("evil.log").exists());
    }

    #[test]
    fn summarize_keeps_head_and_tail() {
        let s = format!("{}{}", "a".repeat(3000), "b".repeat(3000));
        let out = summarize_output(&s);
        assert!(out.starts_with('a') && out.ends_with('b'));
        assert!(out.contains("omitted"));
    }

    #[test]
    fn head_tail_buffer_caps_memory_and_preserves_edges() {
        let mut buf = HeadTailBuffer::new(1500);
        buf.push(&vec![b'H'; 2000]);
        buf.push(&vec![b'M'; 5000]);
        buf.push(&vec![b'T'; 2000]);
        let summary = buf.to_summary();
        assert!(summary.starts_with(&"H".repeat(1000)));
        assert!(summary.ends_with(&"T".repeat(1000)));
        assert!(summary.contains("omitted"));
    }

    #[test]
    fn push_tail_chars_and_prompt_status_rules() {
        let mut s = String::new();
        push_tail_chars(&mut s, "abc", 5);
        push_tail_chars(&mut s, "defg", 5);
        assert_eq!(s, "cdefg");

        assert_eq!(prompt_task_status(Some("end_turn"), None), "ok");
        assert_eq!(prompt_task_status(None, None), "ok");
        assert_eq!(
            prompt_task_status(Some("cancelled"), Some("x")),
            "cancelled"
        );
        assert_eq!(prompt_task_status(Some("timeout"), Some("x")), "timeout");
        assert_eq!(prompt_task_status(None, Some("boom")), "error");
        assert_eq!(prompt_task_status(Some("max_tokens"), None), "error");
    }
}
