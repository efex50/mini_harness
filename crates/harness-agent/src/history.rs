use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use harness_core::fleet::redact::redact_secrets;
use serde::{Deserialize, Serialize};

pub const HISTORY_DIR_ENV: &str = "MINI_HARNESS_HISTORY_DIR";
pub const CHECKPOINT_PREFIX: &str = "[checkpoint]";
pub const CHECKPOINT_MAX_CHARS: usize = 8_000;
pub const DEFAULT_COMPACT_STALE_TTL_SECS: u64 = 172_800; // 48h

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryEntry {
    Meta {
        session_id: String,
        backend: String,
        agent_name: String,
        cwd: String,
        model: Option<String>,
        created_at_secs: u64,
    },
    Turn {
        role: String, // "user" | "assistant" | "system"
        text: String,
        model: Option<String>,
        ts_secs: u64,
    },
    Tool {
        name: String,
        summary: String,
        is_error: bool,
        ts_secs: u64,
    },
    Subagent {
        session_id: String,
        backend: String,
        model: Option<String>,
        worker: Option<String>,
        task_summary: String,
        status: String,
        ts_secs: u64,
        /// Role label (`coder/claude`, ...) when the subagent was launched via a role.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub session_id: String,
    pub backend: String,
    pub agent_name: String,
    pub cwd: String,
    pub model: Option<String>,
    pub updated_at_secs: u64,
    pub turn_count: usize,
    pub preview: String,
}

#[derive(Debug, Clone)]
pub struct HistoryStore {
    dir: PathBuf,
}

impl HistoryStore {
    pub fn default_store() -> Self {
        #[cfg(test)]
        return Self::new(crate::settings::test_sandbox_dir().join("history"));
        #[cfg(not(test))]
        Self::default_store_from_env()
    }

    #[cfg_attr(test, allow(dead_code))]
    fn default_store_from_env() -> Self {
        let dir = resolve_default_history_dir(
            std::env::var_os(HISTORY_DIR_ENV).as_deref(),
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
            std::env::var_os("LOCALAPPDATA").as_deref(),
        );
        Self::new(dir)
    }

    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn session_path(&self, session_id: &str) -> PathBuf {
        let sanitized = sanitize_session_filename(session_id);
        self.dir.join(format!("{sanitized}.jsonl"))
    }

    pub fn subagent_turns_path(&self, session_id: &str) -> PathBuf {
        let sanitized = sanitize_session_filename(session_id);
        self.dir
            .join("subagents")
            .join(format!("{sanitized}.jsonl"))
    }

    pub fn init_session(
        &self,
        session_id: &str,
        backend: &str,
        agent_name: &str,
        cwd: &Path,
        model: Option<&str>,
    ) -> Result<()> {
        std::fs::create_dir_all(&self.dir).with_context(|| {
            format!("failed to create history directory {}", self.dir.display())
        })?;
        let path = self.session_path(session_id);
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.len() > 0
        {
            return Ok(());
        }

        let entry = HistoryEntry::Meta {
            session_id: session_id.to_string(),
            backend: backend.to_string(),
            agent_name: agent_name.to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            model: model.map(ToString::to_string),
            created_at_secs: now_secs(),
        };
        self.append_entry(session_id, &entry)
    }

    pub fn append_entry(&self, session_id: &str, entry: &HistoryEntry) -> Result<()> {
        std::fs::create_dir_all(&self.dir).with_context(|| {
            format!("failed to create history directory {}", self.dir.display())
        })?;
        let path = self.session_path(session_id);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("failed to open history file {}", path.display()))?;
        let line = serde_json::to_string(entry).context("failed to serialize history entry")?;
        writeln!(file, "{line}")
            .with_context(|| format!("failed to write history entry to {}", path.display()))?;
        Ok(())
    }

    pub fn append_turn(
        &self,
        session_id: &str,
        role: &str,
        text: &str,
        model: Option<&str>,
    ) -> Result<()> {
        let entry = HistoryEntry::Turn {
            role: role.to_string(),
            text: text.to_string(),
            model: model.map(ToString::to_string),
            ts_secs: now_secs(),
        };
        self.append_entry(session_id, &entry)
    }

    pub fn append_tool(
        &self,
        session_id: &str,
        name: &str,
        summary: &str,
        is_error: bool,
    ) -> Result<()> {
        let entry = HistoryEntry::Tool {
            name: name.to_string(),
            summary: summary.to_string(),
            is_error,
            ts_secs: now_secs(),
        };
        self.append_entry(session_id, &entry)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_subagent(
        &self,
        parent_session_id: &str,
        session_id: &str,
        backend: &str,
        model: Option<&str>,
        worker: Option<&str>,
        task_summary: &str,
        status: &str,
    ) -> Result<()> {
        self.append_subagent_with_role(
            parent_session_id,
            session_id,
            backend,
            model,
            worker,
            task_summary,
            status,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_subagent_with_role(
        &self,
        parent_session_id: &str,
        session_id: &str,
        backend: &str,
        model: Option<&str>,
        worker: Option<&str>,
        task_summary: &str,
        status: &str,
        role: Option<&str>,
    ) -> Result<()> {
        let entry = HistoryEntry::Subagent {
            session_id: session_id.to_string(),
            backend: backend.to_string(),
            model: model.map(ToString::to_string),
            worker: worker.map(ToString::to_string),
            task_summary: task_summary.to_string(),
            status: status.to_string(),
            ts_secs: now_secs(),
            role: role.map(ToString::to_string).filter(|r| !r.is_empty()),
        };
        self.append_entry(parent_session_id, &entry)
    }

    pub fn append_subagent_turn(
        &self,
        session_id: &str,
        user_prompt: &str,
        assistant_output: &str,
    ) -> Result<()> {
        let path = self.subagent_turns_path(session_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create subagent history directory {}",
                    parent.display()
                )
            })?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("failed to open subagent history file {}", path.display()))?;
        let record = SubagentTurnRecord {
            user: user_prompt.to_string(),
            assistant: assistant_output.to_string(),
            ts_secs: now_secs(),
        };
        let line =
            serde_json::to_string(&record).context("failed to serialize subagent turn record")?;
        writeln!(file, "{line}").with_context(|| {
            format!("failed to write subagent turn record to {}", path.display())
        })?;
        Ok(())
    }

    pub fn load_subagent_turns(
        &self,
        session_id_or_prefix: &str,
    ) -> Option<(String, Vec<(String, String)>)> {
        let needle = session_id_or_prefix.trim();
        if needle.is_empty() {
            return None;
        }
        let subagents_dir = self.dir.join("subagents");
        if !subagents_dir.is_dir() {
            return None;
        }

        let exact_path = self.subagent_turns_path(needle);
        if exact_path.is_file() {
            let turns = load_subagent_turns_from_path(&exact_path);
            if !turns.is_empty() {
                let resolved = exact_path
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .unwrap_or(needle)
                    .to_string();
                return Some((resolved, turns));
            }
            return None;
        }

        let mut matches: Vec<(String, PathBuf)> = Vec::new();
        let entries = std::fs::read_dir(&subagents_dir).ok()?;
        for dir_entry in entries.flatten() {
            let path = dir_entry.path();
            if path.extension().and_then(OsStr::to_str) != Some("jsonl") || !path.is_file() {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(OsStr::to_str) else {
                continue;
            };
            if stem.starts_with(needle) {
                matches.push((stem.to_string(), path));
            }
        }

        if matches.len() != 1 {
            return None;
        }
        let (resolved, path) = matches.into_iter().next()?;
        let turns = load_subagent_turns_from_path(&path);
        if turns.is_empty() {
            None
        } else {
            Some((resolved, turns))
        }
    }

    pub fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>> {
        let path = self.session_path(session_id);
        load_entries_from_path(&path)
    }

    pub fn list_sessions(
        &self,
        cwd_filter: Option<&Path>,
        limit: usize,
    ) -> Result<Vec<SessionSummary>> {
        if !self.dir.exists() || limit == 0 {
            return Ok(Vec::new());
        }

        let canonical_filter = cwd_filter.and_then(|p| std::fs::canonicalize(p).ok());
        let mut records: Vec<(SessionSummary, u128)> = Vec::new();

        for dir_entry in std::fs::read_dir(&self.dir)
            .with_context(|| format!("failed to read history directory {}", self.dir.display()))?
        {
            let Ok(dir_entry) = dir_entry else {
                continue;
            };
            let path = dir_entry.path();
            if path.extension().and_then(OsStr::to_str) != Some("jsonl") || !path.is_file() {
                continue;
            }
            let Ok(entries) = load_entries_from_path(&path) else {
                continue;
            };
            if entries.is_empty() {
                continue;
            }

            let mtime = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            let mtime_secs = mtime.map(|d| d.as_secs()).unwrap_or(0);
            let mtime_nanos = mtime.map(|d| d.as_nanos()).unwrap_or(0);

            let summary = summarize_entries(&path, &entries, mtime_secs);
            if let Some(filter) = cwd_filter
                && !cwd_matches(&summary.cwd, filter, canonical_filter.as_deref())
            {
                continue;
            }
            records.push((summary, mtime_nanos));
        }

        records.sort_by(|(a, a_nanos), (b, b_nanos)| {
            b.updated_at_secs
                .cmp(&a.updated_at_secs)
                .then_with(|| b_nanos.cmp(a_nanos))
                .then_with(|| a.session_id.cmp(&b.session_id))
        });

        records.truncate(limit);
        Ok(records.into_iter().map(|(s, _)| s).collect())
    }

    pub fn resolve_session_id(&self, id_or_prefix: &str) -> Result<String> {
        let needle = id_or_prefix.trim();
        if needle.is_empty() {
            bail!("session id cannot be empty");
        }

        let sessions = self.list_sessions(None, usize::MAX)?;
        if let Some(exact) = sessions.iter().find(|s| s.session_id == needle) {
            return Ok(exact.session_id.clone());
        }

        let matches: Vec<&str> = sessions
            .iter()
            .filter(|s| s.session_id.starts_with(needle))
            .map(|s| s.session_id.as_str())
            .collect();

        match matches.len() {
            0 => bail!("no saved session matching `{needle}`"),
            1 => Ok(matches[0].to_string()),
            _ => bail!(
                "ambiguous session id prefix `{needle}` matches: {}",
                matches.join(", ")
            ),
        }
    }

    pub fn latest_session_for_cwd(&self, cwd: &Path) -> Result<Option<SessionSummary>> {
        let mut for_cwd = self.list_sessions(Some(cwd), 1)?;
        if let Some(first) = for_cwd.pop() {
            return Ok(Some(first));
        }
        let mut any = self.list_sessions(None, 1)?;
        Ok(any.pop())
    }

    pub fn format_replay_context(entries: &[HistoryEntry], max_chars: usize) -> String {
        let turns: Vec<(&str, &str)> = entries
            .iter()
            .filter_map(|entry| match entry {
                HistoryEntry::Turn { role, text, .. }
                    if (role == "user" || role == "assistant") && !text.is_empty() =>
                {
                    let label = if role == "user" { "User" } else { "Assistant" };
                    Some((label, text.as_str()))
                }
                _ => None,
            })
            .collect();

        // Deduplicate subagents by session_id, keeping the latest entry per session_id.
        type SubagentRow<'a> = (
            &'a str,
            &'a str,
            Option<&'a str>,
            Option<&'a str>,
            &'a str,
            &'a str,
            Option<&'a str>,
        );
        let mut subagents: Vec<SubagentRow<'_>> = Vec::new();
        for entry in entries {
            if let HistoryEntry::Subagent {
                session_id,
                backend,
                model,
                worker,
                task_summary,
                status,
                role,
                ..
            } = entry
            {
                subagents.retain(|(sid, ..)| *sid != session_id.as_str());
                subagents.push((
                    session_id.as_str(),
                    backend.as_str(),
                    model.as_deref(),
                    worker.as_deref(),
                    task_summary.as_str(),
                    status.as_str(),
                    role.as_deref(),
                ));
            }
        }

        if turns.is_empty() && subagents.is_empty() {
            return String::new();
        }

        let subagent_block = if subagents.is_empty() {
            String::new()
        } else {
            let mut block = String::from(
                "[Previously spawned subagents (resumable via subagent resume_session=\"<id>\")]:\n",
            );
            for (session_id, backend, model, worker, task_summary, status, role) in subagents {
                let model_str = model.filter(|s| !s.is_empty()).unwrap_or("default");
                let worker_part = worker
                    .filter(|s| !s.is_empty())
                    .map(|w| format!(" worker={w}"))
                    .unwrap_or_default();
                let role_part = role
                    .filter(|s| !s.is_empty())
                    .map(|r| format!(" role={r}"))
                    .unwrap_or_default();
                let clean_task = task_summary
                    .trim()
                    .replace(['\n', '\r'], " ")
                    .replace('"', "'");
                block.push_str(&format!(
                    "- session_id={session_id}{role_part} backend={backend} model={model_str}{worker_part} status={status} task=\"{clean_task}\"\n"
                ));
            }
            block.push('\n');
            block
        };

        if turns.is_empty() {
            return subagent_block;
        }

        const HEADER: &str = "[Previous Conversation History]\n";
        const FOOTER: &str = "[End of Previous Conversation History]\n\n";

        let budget = max_chars.max(1024);
        let overhead =
            HEADER.chars().count() + FOOTER.chars().count() + subagent_block.chars().count();
        let avail = budget.saturating_sub(overhead);

        let mut kept: Vec<String> = Vec::new();
        let mut used = 0usize;

        for (label, text) in turns.into_iter().rev() {
            let formatted = format!("{label}: {text}\n");
            let len = formatted.chars().count();
            if used + len <= avail {
                used += len;
                kept.push(formatted);
            } else {
                if kept.is_empty() && avail > 0 {
                    let prefix = format!("{label}: ");
                    let prefix_len = prefix.chars().count();
                    let body_avail = avail.saturating_sub(prefix_len + 4);
                    let truncated: String = text.chars().take(body_avail).collect();
                    kept.push(format!("{prefix}{truncated}...\n"));
                }
                break;
            }
        }

        kept.reverse();
        let mut out = String::from(HEADER);
        for line in kept {
            out.push_str(&line);
        }
        out.push_str(FOOTER);
        out.push_str(&subagent_block);
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SubagentTurnRecord {
    user: String,
    assistant: String,
    ts_secs: u64,
}

fn sanitize_session_filename(session_id: &str) -> String {
    let mut sanitized: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        sanitized = "session".to_string();
    }
    sanitized
}

fn load_subagent_turns_from_path(path: &Path) -> Vec<(String, String)> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut turns = Vec::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(rec) = serde_json::from_str::<SubagentTurnRecord>(trimmed) {
            turns.push((rec.user, rec.assistant));
        }
    }
    turns
}

fn resolve_default_history_dir(
    override_dir: Option<&OsStr>,
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
    local_app_data: Option<&OsStr>,
) -> PathBuf {
    if let Some(dir) = non_empty_os_str(override_dir) {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = non_empty_os_str(xdg_data_home) {
        return PathBuf::from(xdg).join("mini_harness").join("sessions");
    }
    #[cfg(windows)]
    if let Some(local) = non_empty_os_str(local_app_data) {
        return PathBuf::from(local).join("mini_harness").join("sessions");
    }
    #[cfg(not(windows))]
    let _ = local_app_data;

    if let Some(home_dir) = non_empty_os_str(home) {
        return PathBuf::from(home_dir)
            .join(".local")
            .join("share")
            .join("mini_harness")
            .join("sessions");
    }

    std::env::temp_dir().join("mini_harness_sessions")
}

fn non_empty_os_str(val: Option<&OsStr>) -> Option<&OsStr> {
    val.filter(|s| !s.to_string_lossy().trim().is_empty())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load_entries_from_path(path: &Path) -> Result<Vec<HistoryEntry>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("failed to open history file {}", path.display()));
        }
    };

    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<HistoryEntry>(trimmed) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn summarize_entries(path: &Path, entries: &[HistoryEntry], mtime_secs: u64) -> SessionSummary {
    let fallback_id = path
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or("session")
        .to_string();

    let mut session_id = fallback_id;
    let mut backend = "unknown".to_string();
    let mut agent_name = "unknown".to_string();
    let mut cwd = String::new();
    let mut model: Option<String> = None;
    let mut max_ts = 0u64;
    let mut turn_count = 0usize;
    let mut preview: Option<String> = None;

    for entry in entries {
        match entry {
            HistoryEntry::Meta {
                session_id: sid,
                backend: b,
                agent_name: agent,
                cwd: c,
                model: m,
                created_at_secs,
            } => {
                session_id = sid.clone();
                backend = b.clone();
                agent_name = agent.clone();
                cwd = c.clone();
                if m.is_some() {
                    model = m.clone();
                }
                max_ts = max_ts.max(*created_at_secs);
            }
            HistoryEntry::Turn {
                role,
                text,
                model: m,
                ts_secs,
            } => {
                if m.is_some() {
                    model = m.clone();
                }
                max_ts = max_ts.max(*ts_secs);
                if role == "user" || role == "assistant" {
                    turn_count += 1;
                }
                if role == "user" && preview.is_none() {
                    let compact = text.trim().replace(['\n', '\r'], " ");
                    if !compact.is_empty() {
                        preview = Some(compact.chars().take(80).collect());
                    }
                }
            }
            HistoryEntry::Tool { ts_secs, .. } | HistoryEntry::Subagent { ts_secs, .. } => {
                max_ts = max_ts.max(*ts_secs);
            }
        }
    }

    let updated_at_secs = if max_ts > 0 { max_ts } else { mtime_secs };
    SessionSummary {
        session_id,
        backend,
        agent_name,
        cwd,
        model,
        updated_at_secs,
        turn_count,
        preview: preview.unwrap_or_else(|| "(empty)".to_string()),
    }
}

pub fn cwd_matches(stored_cwd: &str, filter: &Path, canonical_filter: Option<&Path>) -> bool {
    if stored_cwd.is_empty() {
        return false;
    }
    let stored_path = Path::new(stored_cwd);
    if stored_path == filter || stored_cwd == filter.to_string_lossy() {
        return true;
    }
    if let Some(canon_filter) = canonical_filter
        && let Ok(canon_stored) = std::fs::canonicalize(stored_path)
    {
        return canon_stored == canon_filter;
    }
    false
}

/// Timestamp of the newest entry, falling back to the file mtime when no entry has one.
/// Values more than 5 minutes in the future are clamped to `now_secs`.
pub fn last_activity_secs(
    entries: &[HistoryEntry],
    fallback_mtime_secs: Option<u64>,
    now_secs: u64,
) -> Option<u64> {
    let max_ts = entries
        .iter()
        .map(|entry| match entry {
            HistoryEntry::Meta {
                created_at_secs, ..
            } => *created_at_secs,
            HistoryEntry::Turn { ts_secs, .. }
            | HistoryEntry::Tool { ts_secs, .. }
            | HistoryEntry::Subagent { ts_secs, .. } => *ts_secs,
        })
        .max()?;
    let last = if max_ts > 0 {
        max_ts
    } else {
        fallback_mtime_secs.filter(|&secs| secs > 0)?
    };
    Some(if last > now_secs.saturating_add(300) {
        now_secs
    } else {
        last
    })
}

/// Whether a session has been idle longer than `ttl_secs` (`0` disables).
pub fn is_session_stale(last_secs: Option<u64>, now_secs: u64, ttl_secs: u64) -> bool {
    ttl_secs > 0 && last_secs.is_some_and(|t| now_secs.saturating_sub(t) > ttl_secs)
}

/// Whether `entry` is a compaction checkpoint. Only `system` turns qualify.
pub fn is_checkpoint_entry(entry: &HistoryEntry) -> bool {
    matches!(
        entry,
        HistoryEntry::Turn { role, text, .. }
            if role == "system" && text.starts_with(CHECKPOINT_PREFIX)
    )
}

/// Rewrites every `</data` (any ASCII case) to `<\/data` so text cannot close a data block.
fn escape_data_close(text: &str) -> String {
    // ASCII lowercasing keeps byte offsets identical to `text`.
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (start, _) in lower.match_indices("</data") {
        out.push_str(&text[copied..=start]);
        out.push('\\');
        copied = start + 1;
    }
    out.push_str(&text[copied..]);
    out
}

/// Wraps a checkpoint summary in a data block for replay into a prompt.
pub fn format_checkpoint_data_block(summary: &str) -> String {
    format!(
        "<data source=\"checkpoint\">\n{}\n</data>",
        escape_data_close(summary)
    )
}

/// Drops an injected checkpoint block (and anything before it) from a user turn.
fn strip_checkpoint_block(text: &str) -> &str {
    const OPEN: &str = "<data source=\"checkpoint\">";
    const CLOSE: &str = "</data>";
    let lower = text.to_ascii_lowercase();
    let Some(open) = lower.find(OPEN) else {
        return text;
    };
    match lower[open..].find(CLOSE) {
        Some(close) => text[open + close + CLOSE.len()..].trim(),
        None => text,
    }
}

/// Redacts before clipping, so a cut cannot leave a partial secret that no longer matches.
fn redact_clip(text: &str, max_chars: usize) -> String {
    redact_secrets(text).chars().take(max_chars).collect()
}

fn redact_clip_line(text: &str, max_chars: usize) -> String {
    redact_clip(text, max_chars).replace(['\n', '\r'], " ")
}

fn push_section(out: &mut String, title: &str, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    out.push_str(title);
    out.push('\n');
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
}

/// Builds a bounded, redacted summary of a session without calling a model.
/// Tool summaries and outputs are never included.
pub fn build_checkpoint_summary(
    entries: &[HistoryEntry],
    extra_lines: &[String],
    max_chars: usize,
) -> String {
    let mut requests: Vec<&str> = Vec::new();
    let mut reply: Option<&str> = None;
    let mut subagents: Vec<(&str, &str, &str)> = Vec::new();
    let mut tools: Vec<(&str, bool)> = Vec::new();

    for entry in entries {
        match entry {
            HistoryEntry::Turn { role, text, .. } if role == "user" => {
                let request = strip_checkpoint_block(text).trim();
                if !request.is_empty() {
                    requests.push(request);
                }
            }
            HistoryEntry::Turn { role, text, .. } if role == "assistant" => {
                if !text.trim().is_empty() {
                    reply = Some(text.trim());
                }
            }
            HistoryEntry::Subagent {
                session_id,
                status,
                task_summary,
                ..
            } => {
                subagents.retain(|(sid, ..)| *sid != session_id.as_str());
                subagents.push((session_id, status, task_summary));
            }
            HistoryEntry::Tool { name, is_error, .. } => tools.push((name, *is_error)),
            HistoryEntry::Meta { .. } | HistoryEntry::Turn { .. } => {}
        }
    }

    let requests: Vec<String> = requests[requests.len().saturating_sub(8)..]
        .iter()
        .map(|request| format!("- {}", redact_clip_line(request, 300)))
        .collect();
    let reply: Vec<String> = reply
        .map(|text| redact_clip(text, 1500))
        .into_iter()
        .collect();
    let extra: Vec<String> = extra_lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(redact_secrets)
        .collect();
    let subagents: Vec<String> = subagents[subagents.len().saturating_sub(10)..]
        .iter()
        .map(|(session_id, status, task)| {
            format!(
                "- {session_id} status={status} task={}",
                redact_clip_line(task, 100)
            )
        })
        .collect();
    let tools: Vec<String> = tools[tools.len().saturating_sub(10)..]
        .iter()
        .map(|(name, is_error)| {
            let flag = if *is_error { "error" } else { "ok" };
            format!("- {} {flag}", redact_secrets(name))
        })
        .collect();

    let mut out = format!("{CHECKPOINT_PREFIX} Earlier conversation was compacted.\n");
    push_section(&mut out, "Recent user requests:", &requests);
    push_section(&mut out, "Last assistant reply:", &reply);
    push_section(&mut out, "Notes:", &extra);
    push_section(&mut out, "Subagents:", &subagents);
    push_section(&mut out, "Recent tool calls:", &tools);

    redact_secrets(&escape_data_close(&out))
        .chars()
        .take(max_chars)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_default_history_dir_precedence() {
        let p = resolve_default_history_dir(
            Some(OsStr::new("/custom/history")),
            Some(OsStr::new("/xdg/data")),
            Some(OsStr::new("/home/user")),
            None,
        );
        assert_eq!(p, PathBuf::from("/custom/history"));

        let p = resolve_default_history_dir(
            Some(OsStr::new("   ")),
            Some(OsStr::new("/xdg/data")),
            Some(OsStr::new("/home/user")),
            None,
        );
        assert_eq!(p, PathBuf::from("/xdg/data/mini_harness/sessions"));

        let p = resolve_default_history_dir(None, None, Some(OsStr::new("/home/user")), None);
        assert_eq!(
            p,
            PathBuf::from("/home/user/.local/share/mini_harness/sessions")
        );

        let p = resolve_default_history_dir(None, None, None, None);
        assert_eq!(p, std::env::temp_dir().join("mini_harness_sessions"));
    }

    #[test]
    fn sanitizes_session_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::new(dir.path().to_path_buf());

        assert_eq!(
            store.session_path("abc-123_def.456"),
            dir.path().join("abc-123_def.456.jsonl")
        );
        assert_eq!(
            store.session_path("../../etc/passwd"),
            dir.path().join(".._.._etc_passwd.jsonl")
        );
        assert_eq!(store.session_path(""), dir.path().join("session.jsonl"));
        assert_eq!(store.session_path(".."), dir.path().join("session.jsonl"));
    }

    #[test]
    fn init_append_and_load_gracefully_skips_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::new(dir.path().to_path_buf());
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        store
            .init_session(
                "sess-1",
                "agy",
                "Antigravity",
                &workspace,
                Some("gemini-2.5-pro"),
            )
            .unwrap();
        // Calling init_session again on non-empty file should be a no-op.
        store
            .init_session("sess-1", "claude", "Other", &workspace, Some("opus"))
            .unwrap();

        store
            .append_turn("sess-1", "user", "Hello world", Some("gemini-2.5-pro"))
            .unwrap();
        store
            .append_tool("sess-1", "read", "src/lib.rs", false)
            .unwrap();
        store
            .append_turn("sess-1", "assistant", "Hi there!", Some("gemini-2.5-pro"))
            .unwrap();

        // Inject blank and malformed lines.
        let mut f = OpenOptions::new()
            .append(true)
            .open(store.session_path("sess-1"))
            .unwrap();
        writeln!(f).unwrap();
        writeln!(f, "{{not valid json").unwrap();

        let entries = store.load_entries("sess-1").unwrap();
        assert_eq!(entries.len(), 4);
        match &entries[0] {
            HistoryEntry::Meta {
                session_id,
                backend,
                agent_name,
                ..
            } => {
                assert_eq!(session_id, "sess-1");
                assert_eq!(backend, "agy");
                assert_eq!(agent_name, "Antigravity");
            }
            other => panic!("expected Meta, got {other:?}"),
        }
        assert!(matches!(entries[1], HistoryEntry::Turn { .. }));
        assert!(matches!(entries[2], HistoryEntry::Tool { .. }));
        assert!(matches!(entries[3], HistoryEntry::Turn { .. }));

        // Missing session returns empty vec.
        assert!(store.load_entries("does-not-exist").unwrap().is_empty());
    }

    #[test]
    fn list_resolve_and_latest_for_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::new(dir.path().to_path_buf());
        let ws_a = dir.path().join("project_a");
        let ws_b = dir.path().join("project_b");
        let ws_c = dir.path().join("project_c");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        std::fs::create_dir_all(&ws_c).unwrap();

        // Create two sessions with explicit timestamps to verify ordering.
        store
            .append_entry(
                "alpha-111",
                &HistoryEntry::Meta {
                    session_id: "alpha-111".to_string(),
                    backend: "agy".to_string(),
                    agent_name: "agy".to_string(),
                    cwd: ws_a.to_string_lossy().into_owned(),
                    model: Some("m1".to_string()),
                    created_at_secs: 100,
                },
            )
            .unwrap();
        store
            .append_entry(
                "alpha-111",
                &HistoryEntry::Turn {
                    role: "user".to_string(),
                    text: "First question in A".to_string(),
                    model: Some("m1".to_string()),
                    ts_secs: 110,
                },
            )
            .unwrap();

        store
            .append_entry(
                "alpha-222",
                &HistoryEntry::Meta {
                    session_id: "alpha-222".to_string(),
                    backend: "claude".to_string(),
                    agent_name: "claude".to_string(),
                    cwd: ws_b.to_string_lossy().into_owned(),
                    model: None,
                    created_at_secs: 200,
                },
            )
            .unwrap();
        store
            .append_entry(
                "alpha-222",
                &HistoryEntry::Turn {
                    role: "system".to_string(),
                    text: "system note".to_string(),
                    model: None,
                    ts_secs: 205,
                },
            )
            .unwrap();

        store
            .append_entry(
                "beta-333",
                &HistoryEntry::Meta {
                    session_id: "beta-333".to_string(),
                    backend: "agy".to_string(),
                    agent_name: "agy".to_string(),
                    cwd: ws_a.to_string_lossy().into_owned(),
                    model: Some("m2".to_string()),
                    created_at_secs: 300,
                },
            )
            .unwrap();
        store
            .append_entry(
                "beta-333",
                &HistoryEntry::Turn {
                    role: "user".to_string(),
                    text: "a".repeat(100),
                    model: Some("m2".to_string()),
                    ts_secs: 310,
                },
            )
            .unwrap();
        store
            .append_entry(
                "beta-333",
                &HistoryEntry::Turn {
                    role: "assistant".to_string(),
                    text: "reply".to_string(),
                    model: Some("m3".to_string()),
                    ts_secs: 320,
                },
            )
            .unwrap();

        let all = store.list_sessions(None, 10).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].session_id, "beta-333");
        assert_eq!(all[0].updated_at_secs, 320);
        assert_eq!(all[0].turn_count, 2);
        assert_eq!(all[0].preview.chars().count(), 80);
        assert_eq!(all[0].model.as_deref(), Some("m3"));

        assert_eq!(all[1].session_id, "alpha-222");
        assert_eq!(all[1].turn_count, 0); // system turn doesn't count
        assert_eq!(all[1].preview, "(empty)");

        let only_a = store.list_sessions(Some(&ws_a), 10).unwrap();
        assert_eq!(only_a.len(), 2);
        assert_eq!(only_a[0].session_id, "beta-333");
        assert_eq!(only_a[1].session_id, "alpha-111");

        // Resolve exact, unique prefix, ambiguous prefix, and missing.
        assert_eq!(store.resolve_session_id("alpha-111").unwrap(), "alpha-111");
        assert_eq!(store.resolve_session_id("beta").unwrap(), "beta-333");
        let ambig = store.resolve_session_id("alpha-").unwrap_err().to_string();
        assert!(ambig.contains("ambiguous"));
        assert!(ambig.contains("alpha-111"));
        assert!(ambig.contains("alpha-222"));
        let missing = store.resolve_session_id("zzz").unwrap_err().to_string();
        assert!(missing.contains("no saved session matching `zzz`"));

        // latest_session_for_cwd: matches ws_b directly, falls back to global latest for ws_c.
        let latest_b = store.latest_session_for_cwd(&ws_b).unwrap().unwrap();
        assert_eq!(latest_b.session_id, "alpha-222");
        let latest_c = store.latest_session_for_cwd(&ws_c).unwrap().unwrap();
        assert_eq!(latest_c.session_id, "beta-333");
    }

    #[test]
    fn formats_replay_context_with_budget() {
        assert_eq!(HistoryStore::format_replay_context(&[], 4000), "");

        let tool_only = vec![HistoryEntry::Tool {
            name: "ls".to_string(),
            summary: ".".to_string(),
            is_error: false,
            ts_secs: 1,
        }];
        assert_eq!(HistoryStore::format_replay_context(&tool_only, 4000), "");

        let entries = vec![
            HistoryEntry::Turn {
                role: "user".to_string(),
                text: "First".to_string(),
                model: None,
                ts_secs: 1,
            },
            HistoryEntry::Turn {
                role: "system".to_string(),
                text: "Ignored".to_string(),
                model: None,
                ts_secs: 2,
            },
            HistoryEntry::Turn {
                role: "assistant".to_string(),
                text: "Second".to_string(),
                model: None,
                ts_secs: 3,
            },
        ];
        let formatted = HistoryStore::format_replay_context(&entries, 4000);
        assert_eq!(
            formatted,
            "[Previous Conversation History]\nUser: First\nAssistant: Second\n[End of Previous Conversation History]\n\n"
        );

        // Older turns are dropped when budget (min 1024) is exceeded, keeping most recent turns.
        let big_entries = vec![
            HistoryEntry::Turn {
                role: "user".to_string(),
                text: format!("OLD {}", "x".repeat(700)),
                model: None,
                ts_secs: 1,
            },
            HistoryEntry::Turn {
                role: "assistant".to_string(),
                text: format!("RECENT {}", "y".repeat(600)),
                model: None,
                ts_secs: 2,
            },
            HistoryEntry::Turn {
                role: "user".to_string(),
                text: "Latest question".to_string(),
                model: None,
                ts_secs: 3,
            },
        ];
        let bounded = HistoryStore::format_replay_context(&big_entries, 500);
        assert!(bounded.chars().count() <= 1024);
        assert!(!bounded.contains("OLD"));
        assert!(bounded.contains("RECENT"));
        assert!(bounded.contains("Latest question"));
    }

    #[test]
    fn subagent_entry_persistence_and_replay_context_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::new(dir.path().to_path_buf());
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        store
            .init_session("parent-1", "agy", "Antigravity", &workspace, None)
            .unwrap();
        store
            .append_turn("parent-1", "user", "Run checks", None)
            .unwrap();
        store
            .append_subagent(
                "parent-1",
                "sub-aaa",
                "claude",
                Some("haiku"),
                None,
                "initial task",
                "running",
            )
            .unwrap();
        store
            .append_subagent(
                "parent-1",
                "sub-aaa",
                "claude",
                Some("sonnet"),
                Some("gpu-1"),
                "updated task\nline2",
                "completed",
            )
            .unwrap();
        store
            .append_subagent(
                "parent-1",
                "sub-bbb",
                "agy",
                None,
                None,
                "second task",
                "ok",
            )
            .unwrap();

        let entries = store.load_entries("parent-1").unwrap();
        assert_eq!(entries.len(), 5);

        let replay = HistoryStore::format_replay_context(&entries, 4000);
        assert!(replay.contains("User: Run checks"));
        assert!(replay.contains(
            "[Previously spawned subagents (resumable via subagent resume_session=\"<id>\")]:"
        ));
        assert!(!replay.contains("initial task"));
        assert!(replay.contains(
            "- session_id=sub-aaa backend=claude model=sonnet worker=gpu-1 status=completed task=\"updated task line2\""
        ));
        assert!(replay.contains(
            "- session_id=sub-bbb backend=agy model=default status=ok task=\"second task\""
        ));
    }

    #[test]
    fn subagent_turns_persistence_exact_and_prefix_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::new(dir.path().to_path_buf());

        assert!(store.load_subagent_turns("missing").is_none());

        assert_eq!(
            store.subagent_turns_path("sub-alpha-111"),
            dir.path().join("subagents").join("sub-alpha-111.jsonl")
        );

        store
            .append_subagent_turn("sub-alpha-111", "prompt 1", "reply 1")
            .unwrap();
        store
            .append_subagent_turn("sub-alpha-111", "prompt 2", "reply 2")
            .unwrap();
        store
            .append_subagent_turn("sub-beta-222", "beta prompt", "beta reply")
            .unwrap();

        // Inject malformed line to ensure graceful skipping.
        let mut f = OpenOptions::new()
            .append(true)
            .open(store.subagent_turns_path("sub-beta-222"))
            .unwrap();
        writeln!(f, "{{bad json").unwrap();

        let (exact_id, exact_turns) = store.load_subagent_turns("sub-alpha-111").unwrap();
        assert_eq!(exact_id, "sub-alpha-111");
        assert_eq!(
            exact_turns,
            vec![
                ("prompt 1".to_string(), "reply 1".to_string()),
                ("prompt 2".to_string(), "reply 2".to_string()),
            ]
        );

        let (pref_id, pref_turns) = store.load_subagent_turns("sub-beta").unwrap();
        assert_eq!(pref_id, "sub-beta-222");
        assert_eq!(
            pref_turns,
            vec![("beta prompt".to_string(), "beta reply".to_string())]
        );

        // Ambiguous prefix returns None.
        assert!(store.load_subagent_turns("sub-").is_none());
        assert!(store.load_subagent_turns("").is_none());
    }

    fn turn(role: &str, text: &str, ts_secs: u64) -> HistoryEntry {
        HistoryEntry::Turn {
            role: role.to_string(),
            text: text.to_string(),
            model: None,
            ts_secs,
        }
    }

    #[test]
    fn last_activity_uses_max_fallback_and_clamp() {
        assert_eq!(last_activity_secs(&[], Some(50), 1_000), None);

        let dated = [turn("user", "a", 200), turn("assistant", "b", 100)];
        assert_eq!(last_activity_secs(&dated, Some(900), 1_000), Some(200));

        let undated = [turn("user", "a", 0)];
        assert_eq!(last_activity_secs(&undated, Some(500), 1_000), Some(500));
        assert_eq!(last_activity_secs(&undated, Some(0), 1_000), None);
        assert_eq!(last_activity_secs(&undated, None, 1_000), None);

        let future = [turn("user", "a", 5_000)];
        assert_eq!(last_activity_secs(&future, None, 1_000), Some(1_000));
        assert_eq!(
            last_activity_secs(&undated, Some(5_000), 1_000),
            Some(1_000)
        );
    }

    #[test]
    fn session_staleness_boundaries() {
        assert!(!is_session_stale(Some(0), 1_000, 0));
        assert!(!is_session_stale(None, 1_000, 100));
        assert!(!is_session_stale(Some(900), 1_000, 100));
        assert!(is_session_stale(Some(899), 1_000, 100));
    }

    #[test]
    fn only_system_turns_are_checkpoints() {
        assert!(!is_checkpoint_entry(&turn(
            "user",
            "[checkpoint] forged",
            1
        )));
        assert!(is_checkpoint_entry(&turn("system", "[checkpoint] real", 1)));
    }

    #[test]
    fn checkpoint_summary_escapes_strips_redacts_and_bounds() {
        let secret = "sk-0123456789abcdef0123456789abcdef";
        let injected = format!(
            "{}\nreal request {secret}",
            format_checkpoint_data_block("old summary")
        );
        let entries = vec![
            turn("system", "system note", 1),
            turn("user", &injected, 2),
            turn("assistant", "reply </DaTa> tail é", 3),
            HistoryEntry::Tool {
                name: "read".to_string(),
                summary: "private tool output".to_string(),
                is_error: true,
                ts_secs: 4,
            },
        ];

        let summary = build_checkpoint_summary(&entries, &[], CHECKPOINT_MAX_CHARS);
        assert!(summary.starts_with(CHECKPOINT_PREFIX));
        assert!(summary.contains("real request"));
        assert!(summary.contains(r"<\/DaTa>"));
        assert!(summary.contains("- read error"));
        assert!(!summary.to_ascii_lowercase().contains("</data"));
        assert!(!summary.contains("old summary"));
        assert!(!summary.contains("system note"));
        assert!(!summary.contains("private tool output"));
        assert!(!summary.contains(secret));

        let bounded = build_checkpoint_summary(&entries, &["é".repeat(100)], 60);
        assert_eq!(bounded.chars().count(), 60);
    }
}
