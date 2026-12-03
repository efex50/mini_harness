//! Live forwarding of captured `tracing` records to the Neovim debug buffer.
//!
//! The owner (the bridge actor) feeds records in with [`LogForwarder::recv`] and collects the
//! notifications to send with [`LogForwarder::take`]. Nothing here may log through `tracing`.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use harness_diag::{ExportFmt, LogLevel, LogQuery, LogRecord, LogStore};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

/// Records from this target (and below) are never forwarded live: a failing write would
/// otherwise log, forward, fail and log again.
const EXCLUDED_TARGET: &str = "mh::bridge::io";
pub const BATCH_RECORDS: usize = 256;
pub const BATCH_INTERVAL: Duration = Duration::from_millis(100);
pub const STATS_INTERVAL: Duration = Duration::from_secs(1);
pub const SUSTAINED_PER_SEC: f64 = 2000.0;
pub const BURST: usize = 5000;
const MAX_BATCHES_PER_TAKE: usize = 8;

/// What the debug buffer wants to see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogSubscription {
    /// Least severe level to include.
    pub min_level: LogLevel,
    /// Targets, each also matching its `::` children. Empty means all.
    pub targets: Vec<String>,
    /// Case-insensitive substring of the message, target or fields.
    pub grep: Option<String>,
}

impl Default for LogSubscription {
    fn default() -> Self {
        Self {
            min_level: LogLevel::Info,
            targets: Vec::new(),
            grep: None,
        }
    }
}

impl LogSubscription {
    fn query(&self) -> LogQuery {
        LogQuery {
            min_level: Some(self.min_level),
            targets: self.targets.clone(),
            grep: self.grep.clone(),
            ..LogQuery::default()
        }
    }
}

struct Pending {
    record: Arc<LogRecord>,
    repeat_count: u32,
}

impl Pending {
    fn to_json(&self) -> Value {
        let mut value = serde_json::to_value(self.record.as_ref()).unwrap_or_default();
        if let Some(obj) = value.as_object_mut() {
            obj.insert("repeat_count".into(), json!(self.repeat_count));
        }
        value
    }
}

pub struct LogForwarder {
    subscription: Arc<RwLock<LogSubscription>>,
    store: LogStore,
    rx: broadcast::Receiver<Arc<LogRecord>>,
    subscribed: bool,
    pending: VecDeque<Pending>,
    /// Records at or below this sequence number were already covered by a snapshot or clear.
    floor: u64,
    /// Sequence number of the last record the client received.
    last_sent: Option<u64>,
    tokens: f64,
    refilled: Instant,
    flushed: Instant,
    stats_sent: Option<Instant>,
    dropped: BTreeMap<String, u64>,
}

impl LogForwarder {
    pub fn new(store: LogStore) -> Self {
        let now = Instant::now();
        Self {
            subscription: Arc::default(),
            rx: store.subscribe(),
            store,
            subscribed: false,
            pending: VecDeque::new(),
            floor: 0,
            last_sent: None,
            tokens: BURST as f64,
            refilled: now,
            flushed: now,
            stats_sent: None,
            dropped: BTreeMap::new(),
        }
    }

    /// Shared handle to the active filter.
    pub fn subscription(&self) -> Arc<RwLock<LogSubscription>> {
        Arc::clone(&self.subscription)
    }

    pub fn subscribe(&mut self, subscription: LogSubscription) {
        self.drain(Instant::now());
        *self
            .subscription
            .write()
            .unwrap_or_else(PoisonError::into_inner) = subscription;
        self.pending.clear();
        self.dropped.clear();
        self.subscribed = true;
    }

    pub fn unsubscribe(&mut self) {
        self.subscribed = false;
        self.pending.clear();
        self.dropped.clear();
    }

    /// Waits for the next record and queues it. Cancel safe.
    pub async fn recv(&mut self) {
        match self.rx.recv().await {
            Ok(record) => self.ingest(record, Instant::now()),
            Err(RecvError::Lagged(n)) => self.drop_records("unknown", n),
            // Unreachable while `self.store` keeps the sender alive.
            Err(RecvError::Closed) => std::future::pending().await,
        }
    }

    /// Queues everything already waiting in the channel.
    pub fn drain(&mut self, now: Instant) {
        loop {
            match self.rx.try_recv() {
                Ok(record) => self.ingest(record, now),
                Err(TryRecvError::Lagged(n)) => self.drop_records("unknown", n),
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
    }

    fn drop_records(&mut self, level: &str, count: u64) {
        if self.subscribed {
            *self.dropped.entry(level.to_string()).or_default() += count;
        }
    }

    fn ingest(&mut self, record: Arc<LogRecord>, now: Instant) {
        if !self.subscribed
            || record.seq <= self.floor
            || record
                .target
                .strip_prefix(EXCLUDED_TARGET)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        {
            return;
        }
        let matches = self
            .subscription
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .query()
            .matches(&record);
        if !matches {
            return;
        }
        // Duplicates cost neither queue space nor rate budget.
        if let Some(last) = self.pending.back_mut()
            && last.record.level == record.level
            && last.record.target == record.target
            && last.record.message == record.message
        {
            last.repeat_count = last.repeat_count.saturating_add(1);
            return;
        }
        let elapsed = now.saturating_duration_since(self.refilled).as_secs_f64();
        self.refilled = self.refilled.max(now);
        self.tokens = (self.tokens + elapsed * SUSTAINED_PER_SEC).min(BURST as f64);
        if self.tokens < 1.0 || self.pending.len() >= BURST {
            self.drop_records(&record.level.as_str().to_lowercase(), 1);
            return;
        }
        self.tokens -= 1.0;
        self.pending.push_back(Pending {
            record,
            repeat_count: 1,
        });
    }

    /// Error and warning counters used by the sidebar badges.
    pub fn stats(&self) -> Value {
        let stats = self.store.stats();
        let count = |level| stats.by_level.get(&level).copied().unwrap_or(0);
        json!({
            "error": count(LogLevel::Error),
            "warn": count(LogLevel::Warn),
            "total": stats.total,
            "ring_len": stats.ring_len,
        })
    }

    /// Notifications due at `now` as `(method, params)`.
    pub fn take(&mut self, now: Instant) -> Vec<(&'static str, Value)> {
        let mut out = Vec::new();
        if !self.subscribed {
            if self
                .stats_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= STATS_INTERVAL)
            {
                self.stats_sent = Some(now);
                out.push(("log/stats", self.stats()));
            }
            return out;
        }
        let due = now.saturating_duration_since(self.flushed) >= BATCH_INTERVAL;
        if !due && self.pending.len() < BATCH_RECORDS {
            return out;
        }
        while out.len() < MAX_BATCHES_PER_TAKE
            && (self.pending.len() >= BATCH_RECORDS || (due && !self.pending.is_empty()))
        {
            let n = self.pending.len().min(BATCH_RECORDS);
            let batch: Vec<Pending> = self.pending.drain(..n).collect();
            let prev_sent = self.last_sent;
            self.last_sent = batch.last().map(|p| p.record.seq).or(prev_sent);
            let records: Vec<Value> = batch.iter().map(Pending::to_json).collect();
            out.push((
                "log/append",
                json!({"prev_sent": prev_sent, "records": records}),
            ));
        }
        if due {
            self.flushed = now;
            if !self.dropped.is_empty() {
                let by_level = std::mem::take(&mut self.dropped);
                let count: u64 = by_level.values().sum();
                out.push(("log/dropped", json!({"count": count, "by_level": by_level})));
            }
        }
        out
    }

    /// `log/snapshot` payload with the newest `limit` matching records.
    pub fn snapshot(&mut self, limit: usize) -> Value {
        self.drain(Instant::now());
        let mut query = self
            .subscription
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .query();
        query.limit = Some(limit);
        let records = self.store.query(&query);
        let seq = records.last().map(|r| r.seq);
        // Queued records up to here are part of the snapshot.
        if let Some(seq) = seq {
            self.floor = self.floor.max(seq);
            self.pending.retain(|p| p.record.seq > seq);
        }
        self.last_sent = seq;
        let records: Vec<&LogRecord> = records.iter().map(Arc::as_ref).collect();
        json!({"records": records, "seq": seq, "stats": self.stats()})
    }

    pub fn get(&self, seq: u64) -> Option<Arc<LogRecord>> {
        self.store.get(seq)
    }

    /// Empties the ring and the queue. The client keeps its last sequence number, so
    /// `prev_sent` is left alone.
    pub fn clear(&mut self) {
        self.drain(Instant::now());
        self.pending.clear();
        self.dropped.clear();
        self.store.clear();
    }

    /// Writes the matching ring contents to a new `0600` file; never overwrites.
    pub fn export(&self, path: &Path, json: bool) -> io::Result<usize> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = io::BufWriter::new(options.open(path)?);
        let format = if json {
            ExportFmt::Jsonl
        } else {
            ExportFmt::Text
        };
        self.store.export(&LogQuery::default(), &mut file, format)
    }
}

#[cfg(test)]
mod tests {
    use harness_diag::DiagConfig;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    /// Runs `emit` against a private subscriber feeding `forwarder`'s store.
    fn fixture(broadcast_cap: usize) -> (LogForwarder, impl Fn(&dyn Fn())) {
        let (layer, diag) = harness_diag::build_layer(DiagConfig {
            capture: "trace".into(),
            broadcast_cap,
            ..DiagConfig::default()
        })
        .unwrap();
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(layer));
        let emit = move |f: &dyn Fn()| tracing::dispatcher::with_default(&dispatch, f);
        (LogForwarder::new(diag.store), emit)
    }

    fn later() -> Instant {
        Instant::now() + BATCH_INTERVAL * 2
    }

    fn records(out: &[(&str, Value)]) -> Vec<Value> {
        out.iter()
            .filter(|(m, _)| *m == "log/append")
            .flat_map(|(_, p)| p["records"].as_array().unwrap().clone())
            .collect()
    }

    #[test]
    fn filters_by_level_target_grep_and_excludes_bridge_io() {
        let (mut fw, emit) = fixture(1024);
        fw.subscribe(LogSubscription {
            min_level: LogLevel::Warn,
            targets: vec!["mh".into()],
            grep: Some("KEEP".into()),
        });
        emit(&|| {
            tracing::warn!(target: "mh::a", "keep me");
            tracing::info!(target: "mh::a", "keep: too verbose");
            tracing::warn!(target: "other", "keep: wrong target");
            tracing::warn!(target: "mh::a", "no match");
            tracing::error!(target: "mh::bridge::io", "keep: excluded");
            tracing::error!(target: "mh::bridge::io::writer", "keep: excluded child");
        });
        fw.drain(Instant::now());
        let got = records(&fw.take(later()));
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0]["message"], "keep me");
        // Excluded records stay available in the ring.
        assert_eq!(fw.store.stats().total, 6);
    }

    #[test]
    fn merges_consecutive_duplicates_and_tracks_prev_sent() {
        let (mut fw, emit) = fixture(1024);
        fw.subscribe(LogSubscription::default());
        emit(&|| {
            for _ in 0..3 {
                tracing::info!(target: "mh::a", "same");
            }
            tracing::info!(target: "mh::a", "other");
        });
        fw.drain(Instant::now());
        let first = fw.take(later());
        assert_eq!(first[0].1["prev_sent"], Value::Null);
        let got = records(&first);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["repeat_count"], 3);
        assert_eq!(got[1]["repeat_count"], 1);

        // A filtered-out record leaves no gap: prev_sent names the last one sent.
        emit(&|| {
            tracing::debug!(target: "mh::a", "hidden");
            tracing::info!(target: "mh::a", "next");
        });
        fw.drain(Instant::now());
        let second = fw.take(later() + BATCH_INTERVAL);
        assert_eq!(second[0].1["prev_sent"], got[1]["seq"]);
    }

    #[test]
    fn snapshot_get_clear_and_export() {
        let (mut fw, emit) = fixture(1024);
        fw.subscribe(LogSubscription::default());
        emit(&|| {
            tracing::info!("one");
            tracing::warn!("two");
        });
        let snap = fw.snapshot(1);
        assert_eq!(snap["records"].as_array().unwrap().len(), 1);
        assert_eq!(snap["records"][0]["message"], "two");
        assert_eq!(snap["stats"]["warn"], 1);
        assert!(records(&fw.take(later())).is_empty(), "no duplicates");
        let seq = snap["seq"].as_u64().unwrap();
        assert_eq!(fw.get(seq).unwrap().message, "two");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.jsonl");
        assert_eq!(fw.export(&path, true).unwrap(), 2);
        assert!(fw.export(&path, true).is_err(), "never overwrites");

        fw.clear();
        assert!(fw.get(seq).is_none());
        assert!(fw.snapshot(10)["records"].as_array().unwrap().is_empty());
    }

    #[test]
    fn storm_is_throttled_and_counted() {
        let total = BURST + 1000;
        let (mut fw, emit) = fixture(total + 16);
        fw.subscribe(LogSubscription::default());
        emit(&|| {
            for i in 0..total {
                tracing::info!("storm {i}");
            }
        });
        // One instant, so nothing is refilled.
        let now = Instant::now();
        fw.drain(now);
        let mut sent = 0;
        let mut dropped = 0;
        let mut at = later();
        while !fw.pending.is_empty() {
            let out = fw.take(at);
            sent += records(&out).len();
            for (method, params) in &out {
                if *method == "log/append" {
                    assert!(params["records"].as_array().unwrap().len() <= BATCH_RECORDS);
                }
                if *method == "log/dropped" {
                    dropped += params["count"].as_u64().unwrap();
                    assert_eq!(params["by_level"]["info"], params["count"]);
                }
            }
            at += BATCH_INTERVAL;
        }
        assert_eq!((sent, dropped), (BURST, 1000));
    }

    #[test]
    fn channel_overflow_is_reported() {
        let (mut fw, emit) = fixture(4);
        fw.subscribe(LogSubscription::default());
        emit(&|| {
            for i in 0..10 {
                tracing::info!("r{i}");
            }
        });
        fw.drain(Instant::now());
        let out = fw.take(later());
        let dropped = out.iter().find(|(m, _)| *m == "log/dropped").unwrap();
        assert_eq!(dropped.1["by_level"]["unknown"], 6);
    }

    #[test]
    fn unsubscribed_sends_stats_once_per_second() {
        let (mut fw, emit) = fixture(64);
        emit(&|| tracing::error!("boom"));
        fw.drain(Instant::now());
        let now = Instant::now();
        let out = fw.take(now);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].0, &out[0].1["error"]), ("log/stats", &json!(1)));
        assert!(fw.take(now + STATS_INTERVAL / 2).is_empty());
        assert_eq!(fw.take(now + STATS_INTERVAL).len(), 1);
    }
}
