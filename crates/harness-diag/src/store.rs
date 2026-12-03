//! Bounded ring of records with a live broadcast channel.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::broadcast;

use crate::DiagConfig;
use crate::record::{ExportFmt, LogQuery, LogRecord, LogStats};

#[derive(Default)]
struct Ring {
    records: VecDeque<Arc<LogRecord>>,
    bytes: usize,
    next_seq: u64,
    stats: LogStats,
}

struct Inner {
    ring: Mutex<Ring>,
    tx: broadcast::Sender<Arc<LogRecord>>,
    max_records: usize,
    max_bytes: usize,
    msg_max: usize,
    dropped_reentrant: AtomicU64,
    dropped_panic: AtomicU64,
}

/// Cheaply cloneable handle to the captured records.
#[derive(Clone)]
pub struct LogStore {
    inner: Arc<Inner>,
}

impl LogStore {
    pub(crate) fn new(cfg: &DiagConfig) -> Self {
        let (tx, _) = broadcast::channel(cfg.broadcast_cap.max(1));
        Self {
            inner: Arc::new(Inner {
                ring: Mutex::new(Ring::default()),
                tx,
                max_records: cfg.ring_records,
                max_bytes: cfg.ring_bytes,
                msg_max: cfg.msg_max,
                dropped_reentrant: AtomicU64::new(0),
                dropped_panic: AtomicU64::new(0),
            }),
        }
    }

    fn ring(&self) -> MutexGuard<'_, Ring> {
        self.inner
            .ring
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn msg_max(&self) -> usize {
        self.inner.msg_max
    }

    pub(crate) fn count_reentrant(&self) {
        self.inner.dropped_reentrant.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn count_panic(&self) {
        self.inner.dropped_panic.fetch_add(1, Ordering::Relaxed);
    }

    /// Assigns `seq`, retains the record and notifies subscribers. `record` must be redacted.
    pub(crate) fn push(&self, mut record: LogRecord) {
        let size = record.approx_bytes();
        // Evicted records are dropped after the lock is released.
        let mut evicted = Vec::new();
        let record = {
            let mut ring = self.ring();
            ring.next_seq += 1;
            record.seq = ring.next_seq;
            ring.stats.total += 1;
            *ring.stats.by_level.entry(record.level).or_default() += 1;
            let record = Arc::new(record);
            ring.records.push_back(Arc::clone(&record));
            ring.bytes += size;
            while ring.records.len() > self.inner.max_records || ring.bytes > self.inner.max_bytes {
                let Some(old) = ring.records.pop_front() else {
                    break;
                };
                ring.bytes = ring.bytes.saturating_sub(old.approx_bytes());
                evicted.push(old);
            }
            record
        };
        // Fails only when nobody is subscribed.
        let _ = self.inner.tx.send(record);
    }

    /// Receives records captured from now on. Slow receivers observe `Lagged`.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<LogRecord>> {
        self.inner.tx.subscribe()
    }

    fn snapshot(&self) -> Vec<Arc<LogRecord>> {
        self.ring().records.iter().cloned().collect()
    }

    /// Matching records, oldest first.
    pub fn query(&self, query: &LogQuery) -> Vec<Arc<LogRecord>> {
        // Filter outside the lock so a large query never stalls logging.
        let mut out = self.snapshot();
        out.retain(|r| query.matches(r));
        if let Some(limit) = query.limit {
            out.drain(..out.len().saturating_sub(limit));
        }
        out
    }

    pub fn get(&self, seq: u64) -> Option<Arc<LogRecord>> {
        let ring = self.ring();
        // Sequence numbers are pushed in order under the lock.
        let index = ring.records.binary_search_by_key(&seq, |r| r.seq).ok()?;
        ring.records.get(index).cloned()
    }

    /// Empties the ring. Counters and sequence numbers keep increasing.
    pub fn clear(&self) {
        let old = {
            let mut ring = self.ring();
            ring.bytes = 0;
            std::mem::take(&mut ring.records)
        };
        drop(old);
    }

    pub fn stats(&self) -> LogStats {
        let ring = self.ring();
        LogStats {
            ring_len: ring.records.len(),
            ring_bytes: ring.bytes,
            dropped_reentrant: self.inner.dropped_reentrant.load(Ordering::Relaxed),
            dropped_panic: self.inner.dropped_panic.load(Ordering::Relaxed),
            ..ring.stats.clone()
        }
    }

    /// Writes matching records to `w` and returns how many were written.
    pub fn export<W: Write + ?Sized>(
        &self,
        query: &LogQuery,
        w: &mut W,
        fmt: ExportFmt,
    ) -> io::Result<usize> {
        let records = self.query(query);
        for record in &records {
            match fmt {
                ExportFmt::Jsonl => {
                    serde_json::to_writer(&mut *w, record.as_ref())?;
                    w.write_all(b"\n")?;
                }
                ExportFmt::Text => write_text(w, record)?,
            }
        }
        w.flush()?;
        Ok(records.len())
    }
}

fn write_text<W: Write + ?Sized>(w: &mut W, r: &LogRecord) -> io::Result<()> {
    write!(
        w,
        "{} {:5} {}: {}",
        format_utc(r.ts_ms),
        r.level.as_str(),
        r.target,
        r.message
    )?;
    for (key, value) in &r.fields {
        write!(w, " {key}={value}")?;
    }
    if let Some(ref scope) = r.scope {
        write!(w, " [{scope}]")?;
    }
    if let Some(ref file_line) = r.file_line {
        write!(w, " ({file_line})")?;
    }
    writeln!(w)
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` (Howard Hinnant's civil-from-days algorithm).
pub(crate) fn format_utc(ts_ms: u64) -> String {
    let secs = ts_ms / 1000;
    let days = secs / 86_400;
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        secs / 3600 % 24,
        secs / 60 % 60,
        secs % 60,
        ts_ms % 1000
    )
}
