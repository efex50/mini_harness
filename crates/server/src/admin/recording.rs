//! Read access to archived asciinema v2 recordings.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Maximum length of a safe recording identifier (`<shell_id>-<unix_ms>`).
pub const MAX_RECORDING_ID_LEN: usize = 128;

/// Legacy configuration values for shell recording creation.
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

/// Read-only index of existing recordings.
pub struct RecordingStore {
    dir: Option<PathBuf>,
    by_id: HashMap<String, RecordingRecord>,
}

impl RecordingStore {
    /// Opens an archive, ignoring malformed entries and entries without their cast file.
    pub fn open(dir: Option<PathBuf>) -> Self {
        let mut by_id = HashMap::new();
        if let Some(d) = &dir
            && let Ok(file) = File::open(d.join("index.jsonl"))
        {
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                let Ok(rec) = serde_json::from_str::<RecordingRecord>(&line) else {
                    continue;
                };
                if is_safe_recording_id(&rec.id)
                    && rec.file == format!("{}.cast", rec.id)
                    && d.join(&rec.file).is_file()
                {
                    by_id.insert(rec.id.clone(), rec);
                }
            }
        }
        Self { dir, by_id }
    }

    /// Lists finished recordings newest-first, optionally filtered by `worker`.
    pub fn list(&self, worker: Option<&str>, limit: usize) -> Vec<RecordingRecord> {
        let cap = if limit == 0 { 100 } else { limit.min(500) };
        let worker_filter = worker.map(str::trim).filter(|w| !w.is_empty());
        let mut out: Vec<RecordingRecord> = self
            .by_id
            .values()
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
        let rec = self.by_id.get(id)?;
        let path = self.dir.as_ref()?.join(&rec.file);
        std::fs::read(path).ok()
    }
}
