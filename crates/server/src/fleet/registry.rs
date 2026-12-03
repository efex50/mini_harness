use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::fleet::audit::{AuditActor, AuditLog};

const EVENT_CHANNEL_CAPACITY: usize = 256;

#[derive(Debug, Clone)]
pub enum ConnKind {
    Worker {
        worker_id: String,
    },
    Client {
        backend: String,
        cwd: Option<String>,
    },
    FleetSidecar {
        task_id: String,
        worker_id: String,
    },
    Ctl {
        client: String,
    },
    AdminAgent,
}

impl ConnKind {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Worker { .. } => "worker",
            Self::Client { .. } => "client",
            Self::FleetSidecar { .. } => "fleet_sidecar",
            Self::Ctl { .. } => "ctl",
            Self::AdminAgent => "admin_agent",
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Worker { worker_id } => worker_id.clone(),
            Self::Client { backend, .. } => backend.clone(),
            Self::FleetSidecar { task_id, worker_id } => format!("{worker_id}/{task_id}"),
            Self::Ctl { client } => client.clone(),
            Self::AdminAgent => "admin_agent".to_string(),
        }
    }

    pub fn token_connected_label(&self) -> String {
        match self {
            Self::Worker { worker_id } => worker_id.clone(),
            Self::Client { backend, .. } => format!("client:{backend}"),
            Self::FleetSidecar { task_id, worker_id } => format!("sidecar:{worker_id}/{task_id}"),
            Self::Ctl { client } => format!("ctl:{client}"),
            Self::AdminAgent => "admin_agent".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConnEntry {
    pub conn_id: u64,
    pub kind: ConnKind,
    pub peer: SocketAddr,
    pub token_id: String,
    pub token_name: String,
    pub connected_at: Instant,
    pub kill: watch::Sender<bool>,
}

#[derive(Debug, Clone)]
pub struct ConnEntrySnapshot {
    pub conn_id: u64,
    pub kind: ConnKind,
    pub peer: SocketAddr,
    pub token_id: String,
    pub token_name: String,
    pub connected_at: Instant,
}

impl ConnEntrySnapshot {
    pub fn to_base_view(&self) -> ConnView {
        let (cwd, backend, worker_id, task_id) = match &self.kind {
            ConnKind::Worker { worker_id } => (None, None, Some(worker_id.clone()), None),
            ConnKind::Client { backend, cwd } => (cwd.clone(), Some(backend.clone()), None, None),
            ConnKind::FleetSidecar { task_id, worker_id } => {
                (None, None, Some(worker_id.clone()), Some(task_id.clone()))
            }
            ConnKind::Ctl { .. } | ConnKind::AdminAgent => (None, None, None, None),
        };
        let status = match &self.kind {
            ConnKind::Worker { .. } => "online".to_string(),
            _ => "connected".to_string(),
        };
        ConnView {
            conn_id: self.conn_id,
            kind: self.kind.kind_str().to_string(),
            label: self.kind.label(),
            peer: self.peer.to_string(),
            cwd,
            backend,
            worker_id,
            task_id,
            token_id: self.token_id.clone(),
            token_name: self.token_name.clone(),
            connected_secs: self.connected_at.elapsed().as_secs(),
            status,
            rtt_ms: None,
            tags: Vec::new(),
            os: None,
            arch: None,
            permission: None,
            active_tasks: 0,
            inflight: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnView {
    pub conn_id: u64,
    pub kind: String,
    pub label: String,
    pub peer: String,
    pub cwd: Option<String>,
    pub backend: Option<String>,
    pub worker_id: Option<String>,
    pub task_id: Option<String>,
    pub token_id: String,
    pub token_name: String,
    pub connected_secs: u64,
    pub status: String,
    pub rtt_ms: Option<u64>,
    pub tags: Vec<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub permission: Option<String>,
    pub active_tasks: usize,
    pub inflight: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ConnEvent {
    Connected(ConnView),
    Disconnected { conn_id: u64, token_id: String },
    TokenChanged { token_id: String, status: String },
}

struct ConnRegistryInner {
    conns: Mutex<HashMap<u64, ConnEntry>>,
    events: broadcast::Sender<ConnEvent>,
    audit: Option<Arc<AuditLog>>,
}

fn audit_actor_for(entry: &ConnEntry) -> AuditActor {
    AuditActor::new(entry.kind.kind_str())
        .token(entry.token_id.clone(), entry.token_name.clone())
        .peer(entry.peer)
}

#[derive(Clone)]
pub struct ConnRegistry {
    inner: Arc<ConnRegistryInner>,
}

impl Default for ConnRegistry {
    fn default() -> Self {
        Self::new()
    }
}

pub struct ConnGuard {
    conn_id: u64,
    inner: Arc<ConnRegistryInner>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let removed = {
            let mut conns = self
                .inner
                .conns
                .lock()
                .expect("conn registry lock poisoned");
            conns.remove(&self.conn_id)
        };
        if let Some(entry) = removed {
            if let Some(audit) = self.inner.audit.as_ref() {
                audit.ok(
                    "conn.close",
                    audit_actor_for(&entry),
                    Some(entry.kind.token_connected_label()),
                    serde_json::json!({
                        "conn_id": entry.conn_id,
                        "duration_secs": entry.connected_at.elapsed().as_secs(),
                    }),
                );
            }
            let _ = self.inner.events.send(ConnEvent::Disconnected {
                conn_id: entry.conn_id,
                token_id: entry.token_id,
            });
        }
    }
}

impl ConnRegistry {
    pub fn new() -> Self {
        Self::build(None)
    }

    /// Creates a registry that writes `conn.open` / `conn.close` records to `audit`.
    pub fn with_audit(audit: Arc<AuditLog>) -> Self {
        Self::build(Some(audit))
    }

    fn build(audit: Option<Arc<AuditLog>>) -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            inner: Arc::new(ConnRegistryInner {
                conns: Mutex::new(HashMap::new()),
                events,
                audit,
            }),
        }
    }

    /// Registers a live connection and returns an RAII `ConnGuard` that unregisters it on drop.
    pub fn register(&self, entry: ConnEntry) -> ConnGuard {
        let conn_id = entry.conn_id;
        let snapshot = ConnEntrySnapshot {
            conn_id: entry.conn_id,
            kind: entry.kind.clone(),
            peer: entry.peer,
            token_id: entry.token_id.clone(),
            token_name: entry.token_name.clone(),
            connected_at: entry.connected_at,
        };
        let view = snapshot.to_base_view();
        if let Some(audit) = self.inner.audit.as_ref() {
            audit.ok(
                "conn.open",
                audit_actor_for(&entry),
                Some(entry.kind.token_connected_label()),
                serde_json::json!({ "conn_id": entry.conn_id }),
            );
        }

        {
            let mut conns = self
                .inner
                .conns
                .lock()
                .expect("conn registry lock poisoned");
            conns.insert(conn_id, entry);
        }
        let _ = self.inner.events.send(ConnEvent::Connected(view));

        ConnGuard {
            conn_id,
            inner: Arc::clone(&self.inner),
        }
    }

    /// Returns a point-in-time snapshot of all active connections, sorted by `conn_id`.
    pub fn list(&self) -> Vec<ConnEntrySnapshot> {
        let conns = self
            .inner
            .conns
            .lock()
            .expect("conn registry lock poisoned");
        let mut out: Vec<ConnEntrySnapshot> = conns
            .values()
            .map(|e| ConnEntrySnapshot {
                conn_id: e.conn_id,
                kind: e.kind.clone(),
                peer: e.peer,
                token_id: e.token_id.clone(),
                token_name: e.token_name.clone(),
                connected_at: e.connected_at,
            })
            .collect();
        out.sort_by_key(|e| e.conn_id);
        out
    }

    /// Signals a specific connection to terminate immediately. Returns `true` if found.
    pub fn kick(&self, conn_id: u64) -> bool {
        let conns = self
            .inner
            .conns
            .lock()
            .expect("conn registry lock poisoned");
        let Some(entry) = conns.get(&conn_id) else {
            return false;
        };
        let _ = entry.kill.send(true);
        true
    }

    /// Signals all live connections authenticated with `token_id` to terminate immediately.
    /// Returns the number of connections signaled.
    pub fn kick_token(&self, token_id: &str) -> usize {
        let conns = self
            .inner
            .conns
            .lock()
            .expect("conn registry lock poisoned");
        let mut count = 0usize;
        for entry in conns.values() {
            if entry.token_id == token_id {
                let _ = entry.kill.send(true);
                count += 1;
            }
        }
        count
    }

    /// Subscribes to live connection and token lifecycle events.
    pub fn subscribe(&self) -> broadcast::Receiver<ConnEvent> {
        self.inner.events.subscribe()
    }

    /// Broadcasts a token lifecycle status change event.
    pub fn notify_token_changed(&self, token_id: &str, status: &str) {
        let _ = self.inner.events.send(ConnEvent::TokenChanged {
            token_id: token_id.to_string(),
            status: status.to_string(),
        });
    }
}

/// Samples kept per worker for the dashboard sparklines (F9).
pub const HEALTH_HISTORY_LEN: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HealthSample {
    /// Unix seconds.
    pub ts: u64,
    /// 1-minute load average per CPU, as a percentage.
    pub cpu_load: f64,
    pub mem_pct: f64,
    pub disk_pct: f64,
}

impl HealthSample {
    pub fn from_health(h: &crate::fleet::health::WorkerHealth, ts: u64) -> Self {
        let used_pct = |total: Option<u64>, free: Option<u64>| match (total, free) {
            (Some(t), Some(f)) if t > 0 => (t.saturating_sub(f) as f64 / t as f64) * 100.0,
            _ => 0.0,
        };
        let cpu_load = match (h.load, h.cpus) {
            (Some(l), Some(c)) if c > 0 => l[0] / f64::from(c) * 100.0,
            _ => 0.0,
        };
        Self {
            ts,
            cpu_load,
            mem_pct: used_pct(h.mem_total_bytes, h.mem_available_bytes),
            disk_pct: used_pct(h.disk_total_bytes, h.disk_free_bytes),
        }
    }
}

/// Per-worker ring buffers of recent health samples; survives reconnects.
#[derive(Default)]
pub struct HealthHistory {
    rings: Mutex<HashMap<String, std::collections::VecDeque<HealthSample>>>,
}

impl HealthHistory {
    pub fn push(&self, worker_id: &str, sample: HealthSample) {
        let mut rings = self.rings.lock().expect("health history lock poisoned");
        let ring = rings.entry(worker_id.to_string()).or_default();
        ring.push_back(sample);
        while ring.len() > HEALTH_HISTORY_LEN {
            ring.pop_front();
        }
    }

    pub fn get(&self, worker_id: &str) -> Vec<HealthSample> {
        self.rings
            .lock()
            .expect("health history lock poisoned")
            .get(worker_id)
            .map(|r| r.iter().copied().collect())
            .unwrap_or_default()
    }

    pub fn forget(&self, worker_id: &str) {
        self.rings
            .lock()
            .expect("health history lock poisoned")
            .remove(worker_id);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn health_history_is_a_bounded_ring() {
        let history = HealthHistory::default();
        let health = crate::fleet::health::WorkerHealth {
            load: Some([2.0, 0.0, 0.0]),
            cpus: Some(4),
            mem_total_bytes: Some(100),
            mem_available_bytes: Some(25),
            disk_total_bytes: Some(10),
            disk_free_bytes: Some(1),
            ..Default::default()
        };
        for ts in 0..(HEALTH_HISTORY_LEN as u64 + 7) {
            history.push("w", HealthSample::from_health(&health, ts));
        }
        let got = history.get("w");
        assert_eq!(got.len(), HEALTH_HISTORY_LEN);
        assert_eq!(got[0].ts, 7);
        assert_eq!(got[0].cpu_load, 50.0);
        assert_eq!(got[0].mem_pct, 75.0);
        assert_eq!(got[0].disk_pct, 90.0);
        history.forget("w");
        assert!(history.get("w").is_empty());
    }

    use super::*;

    fn sample_entry(
        conn_id: u64,
        kind: ConnKind,
        token_id: &str,
    ) -> (ConnEntry, watch::Receiver<bool>) {
        let (kill_tx, kill_rx) = watch::channel(false);
        let entry = ConnEntry {
            conn_id,
            kind,
            peer: "127.0.0.1:4000".parse().unwrap(),
            token_id: token_id.to_string(),
            token_name: "tok".to_string(),
            connected_at: Instant::now(),
            kill: kill_tx,
        };
        (entry, kill_rx)
    }

    #[test]
    fn register_and_drop_guard_emits_events() {
        let reg = ConnRegistry::new();
        let mut rx = reg.subscribe();

        let (entry, _kill_rx) = sample_entry(
            1,
            ConnKind::Worker {
                worker_id: "w1".into(),
            },
            "tk_11111111",
        );
        let guard = reg.register(entry);
        assert_eq!(reg.list().len(), 1);

        match rx.try_recv().unwrap() {
            ConnEvent::Connected(v) => {
                assert_eq!(v.conn_id, 1);
                assert_eq!(v.kind, "worker");
                assert_eq!(v.label, "w1");
                assert_eq!(v.token_id, "tk_11111111");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        drop(guard);
        assert!(reg.list().is_empty());

        match rx.try_recv().unwrap() {
            ConnEvent::Disconnected { conn_id, token_id } => {
                assert_eq!(conn_id, 1);
                assert_eq!(token_id, "tk_11111111");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn kick_and_kick_token_counts() {
        let reg = ConnRegistry::new();
        let (e1, rx1) = sample_entry(
            1,
            ConnKind::Worker {
                worker_id: "w1".into(),
            },
            "tk_a",
        );
        let (e2, rx2) = sample_entry(
            2,
            ConnKind::Client {
                backend: "agy".into(),
                cwd: Some("/repo".into()),
            },
            "tk_a",
        );
        let (e3, rx3) = sample_entry(
            3,
            ConnKind::Ctl {
                client: "cli".into(),
            },
            "tk_b",
        );
        let _g1 = reg.register(e1);
        let _g2 = reg.register(e2);
        let _g3 = reg.register(e3);

        assert!(!reg.kick(999));
        assert!(reg.kick(3));
        assert!(*rx3.borrow());
        assert!(!*rx1.borrow());
        assert!(!*rx2.borrow());

        assert_eq!(reg.kick_token("tk_missing"), 0);
        assert_eq!(reg.kick_token("tk_a"), 2);
        assert!(*rx1.borrow());
        assert!(*rx2.borrow());
    }
}
