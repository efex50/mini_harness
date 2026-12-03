//! F22: hourly usage buckets per worker and per token.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::fleet::store_util;

const RETENTION_SECS: u64 = 31 * 86_400;
const MAX_BUCKETS: usize = 50_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counters {
    pub rpc_count: u64,
    pub exec_secs: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub prompt_tokens_in: u64,
    pub prompt_tokens_out: u64,
    pub cache_read_tokens: u64,
}

impl Counters {
    pub fn add(&mut self, o: &Counters) {
        for (a, b) in [
            (&mut self.rpc_count, o.rpc_count),
            (&mut self.exec_secs, o.exec_secs),
            (&mut self.bytes_in, o.bytes_in),
            (&mut self.bytes_out, o.bytes_out),
            (&mut self.prompt_tokens_in, o.prompt_tokens_in),
            (&mut self.prompt_tokens_out, o.prompt_tokens_out),
            (&mut self.cache_read_tokens, o.cache_read_tokens),
        ] {
            *a = a.saturating_add(b);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Worker,
    Token,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageRow {
    pub id: String,
    pub total: Counters,
    /// Hour start (unix seconds) and the counters of that hour.
    pub buckets: Vec<(u64, Counters)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Bucket {
    hour: u64,
    token: bool,
    id: String,
    counters: Counters,
}

/// `(hour, is_token, id)` -> counters.
type Buckets = BTreeMap<(u64, bool, String), Counters>;

pub struct UsageStore {
    path: Option<PathBuf>,
    /// Buckets plus a dirty flag.
    inner: Mutex<(Buckets, bool)>,
}

impl UsageStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let saved: Vec<Bucket> = store_util::load(path.as_deref())?;
        let map = saved
            .into_iter()
            .map(|b| ((b.hour, b.token, b.id), b.counters))
            .collect();
        Ok(Self {
            path,
            inner: Mutex::new((map, false)),
        })
    }

    pub fn record(&self, group: GroupBy, id: &str, at: u64, delta: &Counters) {
        if id.is_empty() {
            return;
        }
        let mut g = self.inner.lock().expect("usage lock poisoned");
        let key = (at / 3600 * 3600, group == GroupBy::Token, id.to_string());
        g.0.entry(key).or_default().add(delta);
        g.1 = true;
        while g.0.len() > MAX_BUCKETS {
            g.0.pop_first();
        }
    }

    pub fn query(&self, group: GroupBy, from: u64, to: u64) -> Vec<UsageRow> {
        let g = self.inner.lock().expect("usage lock poisoned");
        let mut rows: BTreeMap<&str, UsageRow> = BTreeMap::new();
        for ((hour, token, id), c) in &g.0 {
            if *token != (group == GroupBy::Token) || *hour + 3600 <= from || *hour > to {
                continue;
            }
            let row = rows.entry(id).or_insert_with(|| UsageRow {
                id: id.clone(),
                total: Counters::default(),
                buckets: Vec::new(),
            });
            row.total.add(c);
            row.buckets.push((*hour, *c));
        }
        rows.into_values().collect()
    }

    /// Drops buckets past retention and writes the store if it changed.
    pub fn flush(&self, now: u64) {
        let mut g = self.inner.lock().expect("usage lock poisoned");
        let before = g.0.len();
        g.0.retain(|(hour, _, _), _| *hour + RETENTION_SECS > now);
        if !g.1 && before == g.0.len() {
            return;
        }
        g.1 = false;
        let saved: Vec<Bucket> =
            g.0.iter()
                .map(|((hour, token, id), counters)| Bucket {
                    hour: *hour,
                    token: *token,
                    id: id.clone(),
                    counters: *counters,
                })
                .collect();
        store_util::save_logged(self.path.as_deref(), &saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hourly_buckets_group_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        let store = UsageStore::open(Some(path.clone())).unwrap();
        let d = Counters {
            rpc_count: 1,
            bytes_out: 10,
            ..Default::default()
        };
        store.record(GroupBy::Worker, "w1", 7200, &d);
        store.record(GroupBy::Worker, "w1", 7300, &d);
        store.record(GroupBy::Worker, "w1", 11_000, &d);
        store.record(GroupBy::Token, "tk", 7200, &d);
        let rows = store.query(GroupBy::Worker, 0, u64::MAX);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].total.rpc_count, 3);
        assert_eq!(rows[0].buckets.len(), 2);
        assert_eq!(store.query(GroupBy::Token, 0, u64::MAX)[0].id, "tk");
        assert_eq!(
            store.query(GroupBy::Worker, 10_800, u64::MAX)[0]
                .total
                .rpc_count,
            1
        );
        store.flush(12_000);
        let reopened = UsageStore::open(Some(path)).unwrap();
        assert_eq!(
            reopened.query(GroupBy::Worker, 0, u64::MAX)[0]
                .total
                .bytes_out,
            30
        );
        reopened.flush(RETENTION_SECS + 100_000);
        assert!(reopened.query(GroupBy::Worker, 0, u64::MAX).is_empty());
    }
}
