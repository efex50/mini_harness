//! R1: server-side tunnel registry. The server only relays bytes between one consumer (ctl
//! connection or admin WebSocket) and one worker; the worker decides what may be reached.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::audit::AuditActor;
use super::server::{FleetState, WorkerHandle};
use crate::fleet::proto::{
    ERR_DENIED, ERR_TIMEOUT, ERR_WORKER_BUSY, ERR_WORKER_DISCONNECTED, TUNNEL_CHUNK_BYTES,
    TUNNEL_CLOSE, TUNNEL_CREDIT, TUNNEL_CREDIT_WINDOW, TUNNEL_DATA, TUNNEL_IDLE_SECS,
    TUNNEL_MAX_LIFETIME_SECS, TUNNEL_MAX_PER_WORKER, TUNNEL_OPEN, TUNNEL_OPEN_TIMEOUT_SECS,
    TunnelCloseParams, TunnelCreditParams, TunnelDataParams, TunnelOpenParams, b64_encode,
    decode_tunnel_chunk,
};

/// What the consumer of a tunnel receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelEvent {
    /// Bytes from the worker; acknowledge them with [`TunnelHandle::credit`].
    Data(Vec<u8>),
    /// The worker consumed this many bytes; [`TunnelHandle::allowance`] grew.
    Credit(u64),
    Closed(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct TunnelView {
    pub id: String,
    pub user: String,
    pub worker: String,
    pub port: u16,
    /// Unix milliseconds.
    pub opened_at: u64,
    /// Consumer to worker.
    pub bytes_in: u64,
    /// Worker to consumer.
    pub bytes_out: u64,
}

pub struct TunnelRequest {
    pub port: u16,
    pub actor: AuditActor,
    pub record: bool,
    /// Set for tunnels owned by a ctl connection.
    pub ctl_conn: Option<u64>,
}

struct TunnelEntry {
    worker: Arc<WorkerHandle>,
    port: u16,
    actor: AuditActor,
    ctl_conn: Option<u64>,
    opened_at: u64,
    started: Instant,
    last_activity: Instant,
    bytes_in: u64,
    bytes_out: u64,
    unacked_in: u64,
    unacked_out: u64,
    events: mpsc::UnboundedSender<TunnelEvent>,
}

impl TunnelEntry {
    fn user(&self) -> String {
        self.actor
            .token_name
            .clone()
            .or_else(|| self.actor.token_id.clone())
            .unwrap_or_else(|| "unknown".to_string())
    }

    fn notify_worker(&self, method: &str, params: Value) -> bool {
        self.worker.rpc.notify_sync(method, params).is_ok()
    }
}

#[derive(Default)]
pub struct TunnelRegistry {
    entries: Mutex<HashMap<String, TunnelEntry>>,
    seq: AtomicU64,
}

impl TunnelRegistry {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, TunnelEntry>> {
        self.entries.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Owning side of a tunnel; dropping it closes the tunnel.
pub struct TunnelHandle {
    state: Arc<FleetState>,
    pub id: String,
    pub events: mpsc::UnboundedReceiver<TunnelEvent>,
}

impl TunnelHandle {
    /// Bytes that may be sent now without exceeding the worker's credit window.
    pub fn allowance(&self) -> usize {
        self.state.tunnel_allowance(&self.id)
    }

    /// Sends at most `min(allowance, 16 KiB)` bytes to the worker.
    pub fn send(&self, data: &[u8]) -> bool {
        self.state.tunnel_send(&self.id, data)
    }

    pub fn credit(&self, bytes: u64) {
        self.state.tunnel_credit(&self.id, bytes);
    }

    pub fn close(&self, reason: &str) {
        self.state.close_tunnel(&self.id, reason);
    }
}

impl Drop for TunnelHandle {
    fn drop(&mut self) {
        self.state.close_tunnel(&self.id, "consumer disconnected");
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl FleetState {
    /// Asks `worker` to connect to its loopback `port`; waits for allowlist and consent checks.
    pub async fn open_tunnel(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        request: TunnelRequest,
    ) -> Result<TunnelHandle, (i64, String)> {
        let TunnelRequest {
            port,
            actor,
            record,
            ctl_conn,
        } = request;
        let worker_id = worker.info.id.clone();
        // Unguessable enough to be unique across restarts; ownership is checked separately.
        let id = format!(
            "tn-{:x}-{}",
            unix_ms(),
            self.tunnels.seq.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, events) = mpsc::unbounded_channel();
        let requester;
        {
            let mut entries = self.tunnels.lock();
            let on_worker = entries
                .values()
                .filter(|e| e.worker.info.id == worker_id)
                .count();
            if on_worker >= TUNNEL_MAX_PER_WORKER {
                return Err((
                    ERR_WORKER_BUSY,
                    format!("max tunnels per worker ({TUNNEL_MAX_PER_WORKER}) reached"),
                ));
            }
            let entry = TunnelEntry {
                worker: Arc::clone(worker),
                port,
                actor: actor.clone(),
                ctl_conn,
                opened_at: unix_ms(),
                started: Instant::now(),
                last_activity: Instant::now(),
                bytes_in: 0,
                bytes_out: 0,
                unacked_in: 0,
                unacked_out: 0,
                events: tx,
            };
            requester = entry.user();
            entries.insert(id.clone(), entry);
        }
        let handle = TunnelHandle {
            state: Arc::clone(self),
            id: id.clone(),
            events,
        };
        let params = TunnelOpenParams {
            tunnel_id: id.clone(),
            port,
            requester,
            record,
        };
        let params = serde_json::to_value(params).map_err(|e| (-32000, e.to_string()))?;
        let reply = tokio::time::timeout(
            Duration::from_secs(TUNNEL_OPEN_TIMEOUT_SECS),
            worker.rpc.request(TUNNEL_OPEN, params),
        )
        .await;
        let detail = json!({ "tunnel_id": id, "port": port, "record": record });
        let failure = match reply {
            Ok(Ok(_)) if self.tunnels.lock().contains_key(&id) => None,
            Ok(Ok(_)) => Some((
                ERR_WORKER_DISCONNECTED,
                "tunnel closed while opening".to_string(),
            )),
            Ok(Err(err)) => Some(super::server::parse_rpc_error(&err)),
            Err(_) => Some((ERR_TIMEOUT, "tunnel/open timed out".to_string())),
        };
        if let Some((code, msg)) = failure {
            self.tunnels.lock().remove(&id);
            // The worker may have connected, or still be waiting for consent.
            if code == ERR_TIMEOUT || code == ERR_WORKER_DISCONNECTED {
                let _ = worker.rpc.notify_sync(
                    TUNNEL_CLOSE,
                    json!({ "tunnel_id": id, "reason": "open abandoned" }),
                );
            }
            if code == ERR_DENIED {
                self.audit
                    .denied("tunnel.open", actor, Some(worker_id), detail, msg.clone());
            } else {
                self.audit
                    .error("tunnel.open", actor, Some(worker_id), detail, msg.clone());
            }
            return Err((code, msg));
        }
        self.audit.ok("tunnel.open", actor, Some(worker_id), detail);
        self.spawn_tunnel_watchdog(id);
        Ok(handle)
    }

    fn spawn_tunnel_watchdog(self: &Arc<Self>, id: String) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let Some(state) = weak.upgrade() else { break };
                let expired = match state.tunnels.lock().get(&id) {
                    None => break,
                    Some(e) if e.last_activity.elapsed().as_secs() >= TUNNEL_IDLE_SECS => {
                        Some("idle timeout")
                    }
                    Some(e) if e.started.elapsed().as_secs() >= TUNNEL_MAX_LIFETIME_SECS => {
                        Some("maximum lifetime reached")
                    }
                    Some(_) => None,
                };
                if let Some(reason) = expired {
                    state.close_tunnel(&id, reason);
                    break;
                }
            }
        });
    }

    pub fn list_tunnels(&self) -> Vec<TunnelView> {
        let mut views: Vec<TunnelView> = self
            .tunnels
            .lock()
            .iter()
            .map(|(id, e)| TunnelView {
                id: id.clone(),
                user: e.user(),
                worker: e.worker.info.id.clone(),
                port: e.port,
                opened_at: e.opened_at,
                bytes_in: e.bytes_in,
                bytes_out: e.bytes_out,
            })
            .collect();
        views.sort_by(|a, b| (a.opened_at, &a.id).cmp(&(b.opened_at, &b.id)));
        views
    }

    /// Closes both ends. Returns `false` if the tunnel does not exist.
    pub fn close_tunnel(&self, id: &str, reason: &str) -> bool {
        let Some(entry) = self.tunnels.lock().remove(id) else {
            return false;
        };
        entry.notify_worker(TUNNEL_CLOSE, json!({ "tunnel_id": id, "reason": reason }));
        let _ = entry.events.send(TunnelEvent::Closed(reason.to_string()));
        self.audit.ok(
            "tunnel.close",
            entry.actor.clone(),
            Some(entry.worker.info.id.clone()),
            json!({
                "tunnel_id": id,
                "port": entry.port,
                "bytes_in": entry.bytes_in,
                "bytes_out": entry.bytes_out,
                "duration_ms": entry.started.elapsed().as_millis() as u64,
                "reason": reason,
            }),
        );
        true
    }

    fn close_tunnels_where(&self, reason: &str, pred: impl Fn(&TunnelEntry) -> bool) {
        let ids: Vec<String> = self
            .tunnels
            .lock()
            .iter()
            .filter(|(_, e)| pred(e))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.close_tunnel(&id, reason);
        }
    }

    pub(super) fn close_tunnels_of_worker_conn(&self, conn_id: u64) {
        self.close_tunnels_where("worker disconnected", |e| e.worker.conn_id == conn_id);
    }

    pub(super) fn close_tunnels_of_ctl(&self, ctl_conn: u64) {
        self.close_tunnels_where("controller disconnected", |e| e.ctl_conn == Some(ctl_conn));
    }

    pub(super) fn close_tunnels_of_token(&self, token_id: &str) {
        self.close_tunnels_where("credential revoked", |e| {
            e.actor.token_id.as_deref() == Some(token_id)
        });
    }

    fn tunnel_allowance(&self, id: &str) -> usize {
        self.tunnels.lock().get(id).map_or(0, |e| {
            TUNNEL_CREDIT_WINDOW
                .saturating_sub(e.unacked_in)
                .min(TUNNEL_CHUNK_BYTES as u64) as usize
        })
    }

    fn tunnel_send(&self, id: &str, data: &[u8]) -> bool {
        let mut entries = self.tunnels.lock();
        let Some(e) = entries.get_mut(id) else {
            return false;
        };
        let n = data.len() as u64;
        if n == 0 || data.len() > TUNNEL_CHUNK_BYTES || e.unacked_in + n > TUNNEL_CREDIT_WINDOW {
            drop(entries);
            self.close_tunnel(id, "flow control violation");
            return false;
        }
        e.unacked_in += n;
        e.bytes_in += n;
        e.last_activity = Instant::now();
        e.notify_worker(
            TUNNEL_DATA,
            json!({ "tunnel_id": id, "b64": b64_encode(data) }),
        )
    }

    fn tunnel_credit(&self, id: &str, bytes: u64) {
        if let Some(e) = self.tunnels.lock().get_mut(id) {
            let n = bytes.min(e.unacked_out);
            e.unacked_out -= n;
            e.notify_worker(TUNNEL_CREDIT, json!({ "tunnel_id": id, "bytes": n }));
        }
    }

    /// Tunnel notification from a worker connection; other connections' ids are ignored.
    pub(super) fn route_worker_tunnel(&self, conn_id: u64, method: &str, params: Value) {
        let owned = |id: &str| {
            self.tunnels
                .lock()
                .get(id)
                .is_some_and(|e| e.worker.conn_id == conn_id)
        };
        match method {
            TUNNEL_DATA => {
                let Ok(p) = serde_json::from_value::<TunnelDataParams>(params) else {
                    return;
                };
                if !owned(&p.tunnel_id) {
                    return;
                }
                let ok = decode_tunnel_chunk(&p.b64).is_some_and(|data| {
                    let mut entries = self.tunnels.lock();
                    let Some(e) = entries.get_mut(&p.tunnel_id) else {
                        return true;
                    };
                    let n = data.len() as u64;
                    if e.unacked_out + n > TUNNEL_CREDIT_WINDOW {
                        return false;
                    }
                    e.unacked_out += n;
                    e.bytes_out += n;
                    e.last_activity = Instant::now();
                    e.events.send(TunnelEvent::Data(data)).is_ok()
                });
                if !ok {
                    self.close_tunnel(&p.tunnel_id, "flow control violation");
                }
            }
            TUNNEL_CREDIT => {
                if let Ok(p) = serde_json::from_value::<TunnelCreditParams>(params)
                    && let Some(e) = self.tunnels.lock().get_mut(&p.tunnel_id)
                    && e.worker.conn_id == conn_id
                {
                    let n = p.bytes.min(e.unacked_in);
                    e.unacked_in -= n;
                    let _ = e.events.send(TunnelEvent::Credit(n));
                }
            }
            TUNNEL_CLOSE => {
                if let Ok(p) = serde_json::from_value::<TunnelCloseParams>(params)
                    && owned(&p.tunnel_id)
                {
                    let reason: String = p.reason.chars().take(200).collect();
                    self.close_tunnel(&p.tunnel_id, &reason);
                }
            }
            _ => {}
        }
    }

    /// Tunnel notification from a ctl connection; only its own tunnels are affected.
    pub(super) fn route_ctl_tunnel(&self, ctl_conn: u64, method: &str, params: Value) {
        let Some(id) = params.get("tunnel_id").and_then(Value::as_str) else {
            return;
        };
        let id = id.to_string();
        if !self
            .tunnels
            .lock()
            .get(&id)
            .is_some_and(|e| e.ctl_conn == Some(ctl_conn))
        {
            return;
        }
        match method {
            TUNNEL_DATA => {
                match params
                    .get("b64")
                    .and_then(Value::as_str)
                    .and_then(decode_tunnel_chunk)
                {
                    Some(data) => {
                        self.tunnel_send(&id, &data);
                    }
                    None => {
                        self.close_tunnel(&id, "invalid data");
                    }
                }
            }
            TUNNEL_CREDIT => {
                if let Some(n) = params.get("bytes").and_then(Value::as_u64) {
                    self.tunnel_credit(&id, n);
                }
            }
            TUNNEL_CLOSE => {
                self.close_tunnel(&id, "closed by controller");
            }
            _ => {}
        }
    }
}
