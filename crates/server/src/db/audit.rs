//! SQLite `audit_index` persistence and indexed queries for [`AuditLog`].
//!
//! `audit.jsonl` remains the append-only authoritative log; this module indexes entries into
//! `audit_index` for fast filtered queries by `ts_ms`, `action`, `outcome`, and `seq`.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use rusqlite::types::Value as SqlValue;
use rusqlite::{TransactionBehavior, params, params_from_iter};
use serde_json::Value;

use super::{ServerDb, ServerDbInner, canonical_cache_key, i64_to_u64, u64_to_i64};
use crate::fleet::audit::{
    AUDIT_RING_CAPACITY, AuditActor, AuditLog, AuditOutcome, AuditQuery, AuditRecord,
};

static AUDIT_DBS: OnceLock<Mutex<HashMap<PathBuf, Weak<ServerDbInner>>>> = OnceLock::new();

fn audit_db_map() -> &'static Mutex<HashMap<PathBuf, Weak<ServerDbInner>>> {
    AUDIT_DBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_audit_db(path: &Path, db: &Arc<ServerDb>) {
    let key = canonical_cache_key(path);
    if let Ok(mut map) = audit_db_map().lock() {
        map.retain(|_, v| v.strong_count() > 0);
        map.insert(key, Arc::downgrade(&db.inner));
    }
}

fn lookup_audit_db(path: &Path) -> Option<ServerDb> {
    let key = canonical_cache_key(path);
    let mut map = audit_db_map().lock().ok()?;
    map.retain(|_, v| v.strong_count() > 0);
    map.get(&key)
        .and_then(Weak::upgrade)
        .map(|inner| ServerDb { inner })
}

fn outcome_to_str(outcome: AuditOutcome) -> &'static str {
    match outcome {
        AuditOutcome::Ok => "ok",
        AuditOutcome::Error => "error",
        AuditOutcome::Denied => "denied",
    }
}

fn parse_outcome(raw: &str) -> rusqlite::Result<AuditOutcome> {
    match raw {
        "ok" => Ok(AuditOutcome::Ok),
        "error" => Ok(AuditOutcome::Error),
        "denied" => Ok(AuditOutcome::Denied),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown audit outcome `{other}`"),
            )),
        )),
    }
}

impl ServerDb {
    pub fn audit_index_count(&self) -> anyhow::Result<u64> {
        self.with_conn(|conn| {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM audit_index", params![], |row| {
                    row.get(0)
                })?;
            Ok(i64_to_u64(count)?)
        })
    }

    pub fn index_audit_record(&self, rec: &AuditRecord) -> anyhow::Result<bool> {
        Ok(self.index_audit_records(std::slice::from_ref(rec))? > 0)
    }

    /// Inserts `records` in slice order (chronological) idempotently into `audit_index`.
    pub fn index_audit_records(&self, records: &[AuditRecord]) -> anyhow::Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO audit_index (
                    seq, ts_ms, action, outcome, actor_token_id, actor_token_name,
                    actor_role, actor_peer, actor_admin_level, target, detail_json, error
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            let mut inserted = 0usize;
            for rec in records {
                let seq = u64_to_i64(rec.seq)?;
                let ts_ms = u64_to_i64(rec.ts_ms)?;
                let detail_json = serde_json::to_string(&rec.detail)?;
                let changed = stmt.execute(params![
                    seq,
                    ts_ms,
                    rec.action,
                    outcome_to_str(rec.outcome),
                    rec.actor.token_id,
                    rec.actor.token_name,
                    rec.actor.role,
                    rec.actor.peer,
                    rec.actor.admin_level,
                    rec.target,
                    detail_json,
                    rec.error,
                ])?;
                inserted += changed;
            }
            drop(stmt);
            tx.commit()?;
            Ok(inserted)
        })
    }

    /// Queries `audit_index` using the same semantics as [`AuditLog::recent`] (newest first).
    pub fn query_audit_index(&self, q: &AuditQuery) -> anyhow::Result<Vec<AuditRecord>> {
        let limit = if q.limit == 0 {
            200
        } else {
            q.limit.min(AUDIT_RING_CAPACITY)
        };
        let mut clauses: Vec<&'static str> = Vec::new();
        let mut params: Vec<SqlValue> = Vec::new();

        if let Some(before) = q.before_seq {
            clauses.push("seq < ?");
            params.push(SqlValue::Integer(u64_to_i64(before)?));
        }
        if let Some(prefix) = q.action_prefix.as_deref().filter(|p| !p.is_empty()) {
            clauses.push("instr(action, ?) = 1");
            params.push(SqlValue::Text(prefix.to_string()));
        }
        if let Some(outcome) = q.outcome {
            clauses.push("outcome = ?");
            params.push(SqlValue::Text(outcome_to_str(outcome).to_string()));
        }
        if let Some(needle) = q
            .contains
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
        {
            clauses.push(
                "(instr(lower(COALESCE(actor_token_id, '')), ?) > 0
                  OR instr(lower(COALESCE(actor_token_name, '')), ?) > 0
                  OR instr(lower(COALESCE(actor_peer, '')), ?) > 0
                  OR instr(lower(COALESCE(target, '')), ?) > 0)",
            );
            for _ in 0..4 {
                params.push(SqlValue::Text(needle.clone()));
            }
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT seq, ts_ms, action, outcome, actor_token_id, actor_token_name,
                    actor_role, actor_peer, actor_admin_level, target, detail_json, error
             FROM audit_index
             {where_sql}
             ORDER BY id DESC
             LIMIT ?"
        );
        params.push(SqlValue::Integer(u64_to_i64(limit as u64)?));

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
                let detail_raw: String = row.get(10)?;
                let detail: Value = serde_json::from_str(&detail_raw).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        10,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                let outcome_raw: String = row.get(3)?;
                Ok(AuditRecord {
                    seq: i64_to_u64(row.get(0)?)?,
                    ts_ms: i64_to_u64(row.get(1)?)?,
                    action: row.get(2)?,
                    outcome: parse_outcome(&outcome_raw)?,
                    actor: AuditActor {
                        token_id: row.get(4)?,
                        token_name: row.get(5)?,
                        role: row.get(6)?,
                        peer: row.get(7)?,
                        admin_level: row.get(8)?,
                    },
                    target: row.get(9)?,
                    detail,
                    error: row.get(11)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }
}

fn load_jsonl_records(path: &Path) -> Vec<AuditRecord> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Ok(rec) = serde_json::from_str::<AuditRecord>(&line) {
            out.push(rec);
        }
    }
    out
}

impl AuditLog {
    /// Opens an append-only JSONL audit log at `path` and attaches `db` for `audit_index`.
    pub fn open_with_db(path: impl Into<PathBuf>, db: Arc<ServerDb>) -> anyhow::Result<Self> {
        let log = Self::open(path)?;
        log.attach_db(db)?;
        Ok(log)
    }

    /// Associates `db` with this audit log's file path and indexes existing records.
    pub fn attach_db(&self, db: Arc<ServerDb>) -> anyhow::Result<usize> {
        if let Some(path) = self.path() {
            register_audit_db(&path, &db);
        }
        self.sync_index_with_db(&db)
    }

    /// Indexes recent (and, on initial load, existing JSONL) records into `db.audit_index`.
    pub fn sync_index_with_db(&self, db: &ServerDb) -> anyhow::Result<usize> {
        let mut total = 0usize;
        if let Some(path) = self.path()
            && db.audit_index_count()? == 0
        {
            let file_recs = load_jsonl_records(&path);
            total += db.index_audit_records(&file_recs)?;
        }
        let mut recent = self.recent(&AuditQuery {
            limit: AUDIT_RING_CAPACITY,
            ..Default::default()
        });
        recent.reverse();
        total += db.index_audit_records(&recent)?;
        Ok(total)
    }

    /// Syncs and queries `audit_index` when a DB is attached for this log's path, otherwise
    /// falls back to the in-memory ring.
    pub fn query_indexed(&self, q: &AuditQuery) -> anyhow::Result<Vec<AuditRecord>> {
        if let Some(path) = self.path()
            && let Some(db) = lookup_audit_db(&path)
        {
            return self.query_indexed_with_db(&db, q);
        }
        Ok(self.recent(q))
    }

    /// Syncs new records to `db` and queries `audit_index`.
    pub fn query_indexed_with_db(
        &self,
        db: &ServerDb,
        q: &AuditQuery,
    ) -> anyhow::Result<Vec<AuditRecord>> {
        self.sync_index_with_db(db)?;
        db.query_audit_index(q)
    }
}
