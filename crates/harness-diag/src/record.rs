//! Log record, query and statistics types.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Severity, ordered from most severe (`Error`) to most verbose (`Trace`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }
}

impl From<&tracing::Level> for LogLevel {
    fn from(level: &tracing::Level) -> Self {
        match *level {
            tracing::Level::ERROR => Self::Error,
            tracing::Level::WARN => Self::Warn,
            tracing::Level::INFO => Self::Info,
            tracing::Level::DEBUG => Self::Debug,
            tracing::Level::TRACE => Self::Trace,
        }
    }
}

/// One captured, already redacted event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    pub seq: u64,
    /// Milliseconds since the Unix epoch.
    pub ts_ms: u64,
    pub level: LogLevel,
    pub target: String,
    pub file_line: Option<String>,
    pub message: String,
    /// Event fields, plus `tab` inherited from an enclosing span.
    pub fields: BTreeMap<String, String>,
    /// Enclosing span names, outermost first, joined with `:`.
    pub scope: Option<String>,
}

impl LogRecord {
    pub(crate) fn approx_bytes(&self) -> usize {
        let fields: usize = self.fields.iter().map(|(k, v)| k.len() + v.len()).sum();
        std::mem::size_of::<Self>()
            + self.target.len()
            + self.file_line.as_ref().map_or(0, String::len)
            + self.message.len()
            + self.scope.as_ref().map_or(0, String::len)
            + fields
    }
}

/// Filter over retained records; unset members match everything.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogQuery {
    /// Least severe level to include (`Warn` matches warnings and errors).
    pub min_level: Option<LogLevel>,
    /// Targets to include, each also matching its `::` children. Empty means all.
    pub targets: Vec<String>,
    /// Case-insensitive substring of the message, target or fields.
    pub grep: Option<String>,
    /// Earliest `ts_ms` to include.
    pub since_ms: Option<u64>,
    /// Value of the `tab` field.
    pub tab: Option<u64>,
    /// Keep only the newest N matches.
    pub limit: Option<usize>,
}

impl LogQuery {
    pub fn matches(&self, record: &LogRecord) -> bool {
        if self.min_level.is_some_and(|min| record.level > min) {
            return false;
        }
        if self.since_ms.is_some_and(|since| record.ts_ms < since) {
            return false;
        }
        if !self.targets.is_empty()
            && !self.targets.iter().any(|t| {
                record
                    .target
                    .strip_prefix(t.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
            })
        {
            return false;
        }
        if let Some(tab) = self.tab
            && record.fields.get("tab") != Some(&tab.to_string())
        {
            return false;
        }
        if let Some(ref needle) = self.grep {
            let needle = needle.to_lowercase();
            let hit = |s: &str| s.to_lowercase().contains(&needle);
            if !hit(&record.message)
                && !hit(&record.target)
                && !record.fields.iter().any(|(k, v)| hit(k) || hit(v))
            {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFmt {
    Text,
    Jsonl,
}

/// Counters are cumulative and survive `clear`; `ring_*` describe the current contents.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogStats {
    pub total: u64,
    pub by_level: BTreeMap<LogLevel, u64>,
    pub ring_len: usize,
    pub ring_bytes: usize,
    pub dropped_reentrant: u64,
    pub dropped_panic: u64,
}
