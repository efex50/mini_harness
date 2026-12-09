//! R1/F21 port forwarding on the worker: `127.0.0.1:<allowed port>` only, with desktop ports gated
//! by user consent (R4) and every decision written to the local access log (R12).

use std::net::{Ipv4Addr, SocketAddr};

use harness_core::fleet::proto::{
    ERR_TIMEOUT, TUNNEL_CHUNK_BYTES, TUNNEL_CLOSE, TUNNEL_CREDIT, TUNNEL_CREDIT_WINDOW,
    TUNNEL_DATA, TUNNEL_IDLE_SECS, TUNNEL_MAX_LIFETIME_SECS, TUNNEL_MAX_PER_WORKER,
    TunnelCloseParams, TunnelCreditParams, TunnelDataParams, TunnelOpenParams, decode_tunnel_chunk,
};
use harness_core::kvkk::{ACCESS_LOG_FILE_NAME, AccessEntry, KvkkPolicy, LocalAccessLog, unix_now};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::*;
use crate::desktop_consent::{
    DesktopConsentGate, END_SESSION_EXIT_CODE, SessionInfo, is_desktop_port, sanitize_requester,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default access log location: next to the worker identity file.
pub fn default_access_log_path(identity_file: Option<&Path>) -> PathBuf {
    let identity = identity_file
        .map(Path::to_path_buf)
        .unwrap_or_else(default_worker_identity_path);
    identity
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf)
        .join(ACCESS_LOG_FILE_NAME)
}

/// Consent gate and access log shared by all connections of one worker process.
pub(super) struct DesktopHost {
    gate: DesktopConsentGate,
    access: LocalAccessLog,
}

impl DesktopHost {
    pub(super) fn load(cfg: &WorkerConfig) -> anyhow::Result<Arc<Self>> {
        let policy = match cfg.kvkk_policy_file.as_deref() {
            Some(path) => KvkkPolicy::load(path)?,
            None => KvkkPolicy::default(),
        };
        if !policy.require_consent && !cfg.allow_unattended_desktop {
            return Err(anyhow!(
                "KVKK require_consent=false also needs the local --allow-unattended-desktop flag"
            ));
        }
        let path = cfg
            .access_log_file
            .clone()
            .unwrap_or_else(|| default_access_log_path(cfg.identity_file.as_deref()));
        Ok(Arc::new(Self {
            gate: DesktopConsentGate::new(
                cfg.allow_unattended_desktop,
                cfg.desktop_consent_cmd.clone(),
                policy,
            ),
            access: LocalAccessLog::new(path),
        }))
    }

    /// Applies the retention period to the access log.
    pub(super) fn purge(&self) {
        let days = self.gate.policy().retention_days;
        if let Err(err) = self.access.purge(days, unix_now()) {
            eprintln!("[worker] access log retention purge failed: {err}");
        }
    }
}

struct TunnelEntry {
    data_tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Bytes received from the server and not yet credited back.
    inbound_unacked: Arc<std::sync::atomic::AtomicU64>,
    /// Bytes sent to the server and not yet credited.
    outbound_unacked: watch::Sender<u64>,
    cancel: watch::Sender<Option<String>>,
}

#[derive(Default)]
pub(super) struct TunnelTable(std::sync::Mutex<HashMap<String, TunnelEntry>>);

impl TunnelTable {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, TunnelEntry>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn cancel(&self, id: &str, reason: &str) {
        if let Some(entry) = self.lock().get(id) {
            entry.cancel.send_if_modified(|cur| {
                let first = cur.is_none();
                if first {
                    *cur = Some(reason.to_string());
                }
                first
            });
        }
    }

    pub(super) fn cancel_all(&self, reason: &str) {
        let ids: Vec<String> = self.lock().keys().cloned().collect();
        for id in ids {
            self.cancel(&id, reason);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// Frees the tunnel slot on every exit path.
struct Slot {
    runtime: Arc<WorkerRuntime>,
    id: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.runtime.tunnels.lock().remove(&self.id);
    }
}

struct Opened {
    stream: TcpStream,
    data_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    inbound_unacked: Arc<std::sync::atomic::AtomicU64>,
    outbound_rx: watch::Receiver<u64>,
    cancel_rx: watch::Receiver<Option<String>>,
    info: SessionInfo,
    consent: &'static str,
    slot: Slot,
}

async fn cancelled(rx: &mut watch::Receiver<Option<String>>) -> String {
    match rx.wait_for(Option::is_some).await {
        Ok(reason) => reason.clone().unwrap_or_default(),
        Err(_) => "closed".to_string(),
    }
}

impl WorkerRuntime {
    fn record_access(
        &self,
        event: &str,
        info: &SessionInfo,
        consent: &str,
        duration: Option<Duration>,
        detail: &str,
    ) -> std::io::Result<()> {
        wlog!(
            self,
            "tunnel {event}: id={} port={} requester={} consent={consent} {detail}",
            info.tunnel_id,
            info.port,
            info.requester
        );
        self.desktop.access.append(AccessEntry {
            ts: unix_now(),
            event: event.to_string(),
            kind: if is_desktop_port(info.port) {
                "desktop"
            } else {
                "port-forward"
            }
            .to_string(),
            requester: info.requester.clone(),
            tunnel_id: info.tunnel_id.clone(),
            port: info.port,
            consent: consent.to_string(),
            duration_secs: duration.map(|d| d.as_secs()),
            recording: info.recording,
            detail: detail.to_string(),
            prev_sha256: String::new(),
        })
    }

    fn reject_tunnel(&self, info: &SessionInfo, consent: &str, reason: String) -> (i64, String) {
        if let Err(err) = self.record_access("rejected", info, consent, None, &reason) {
            wlog!(self, error: "access log write failed: {err}");
        }
        (ERR_DENIED, reason)
    }

    async fn prepare_tunnel(self: &Arc<Self>, params: Value) -> Result<Opened, (i64, String)> {
        let params: TunnelOpenParams = serde_json::from_value(params)
            .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid params: {e}")))?;
        if params.tunnel_id.is_empty() || params.tunnel_id.len() > 64 || params.port == 0 {
            return Err((ERR_INVALID_PARAMS, "invalid tunnel id or port".to_string()));
        }
        let info = SessionInfo {
            requester: sanitize_requester(&params.requester),
            tunnel_id: params.tunnel_id,
            port: params.port,
            recording: params.record,
        };
        if !self.cfg.allow_port_forward.contains(info.port) {
            return Err(self.reject_tunnel(
                &info,
                "denied",
                format!(
                    "port {} is not allowed on this worker (restart it with \
                     --allow-port-forward {})",
                    info.port, info.port
                ),
            ));
        }
        if self.draining.load(Ordering::SeqCst) {
            return Err((ERR_WORKER_BUSY, "worker is draining".to_string()));
        }
        let desktop = is_desktop_port(info.port);
        if info.recording && !(desktop && self.desktop.gate.policy().recording_enabled) {
            return Err(self.reject_tunnel(
                &info,
                "denied",
                "session recording is disabled on this worker (set recording_enabled in \
                 --kvkk-policy-file, or connect without recording)"
                    .to_string(),
            ));
        }

        let (data_tx, data_rx) = mpsc::unbounded_channel();
        let (outbound_tx, outbound_rx) = watch::channel(0u64);
        let (cancel_tx, mut cancel_rx) = watch::channel(None);
        let inbound_unacked = Arc::new(std::sync::atomic::AtomicU64::new(0));
        {
            let mut table = self.tunnels.lock();
            if table.len() >= TUNNEL_MAX_PER_WORKER {
                return Err((
                    ERR_WORKER_BUSY,
                    format!("worker max tunnels ({TUNNEL_MAX_PER_WORKER}) reached"),
                ));
            }
            if table.contains_key(&info.tunnel_id) {
                return Err((ERR_INVALID_PARAMS, "duplicate tunnel id".to_string()));
            }
            table.insert(
                info.tunnel_id.clone(),
                TunnelEntry {
                    data_tx,
                    inbound_unacked: Arc::clone(&inbound_unacked),
                    outbound_unacked: outbound_tx,
                    cancel: cancel_tx,
                },
            );
        }
        let slot = Slot {
            runtime: Arc::clone(self),
            id: info.tunnel_id.clone(),
        };

        let consent = if desktop {
            let decision = tokio::select! {
                d = self.desktop.gate.request(&info) => d,
                reason = cancelled(&mut cancel_rx) => {
                    return Err(self.reject_tunnel(&info, "denied", format!("cancelled: {reason}")));
                }
            };
            if !decision.allows() {
                return Err(self.reject_tunnel(
                    &info,
                    decision.as_str(),
                    format!(
                        "desktop access was not approved by the user ({})",
                        decision.as_str()
                    ),
                ));
            }
            decision.as_str()
        } else {
            "not_required"
        };

        // The target is always loopback: the server only ever chooses the port.
        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, info.port));
        let stream = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(target)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                let msg = harness_core::fleet::redact::redact_secrets(&format!(
                    "connect to {target} failed: {err}"
                ));
                let _ = self.record_access("rejected", &info, consent, None, &msg);
                return Err((-32000, msg));
            }
            Err(_) => return Err((ERR_TIMEOUT, format!("connect to {target} timed out"))),
        };
        if cancel_rx.borrow().is_some() {
            return Err(self.reject_tunnel(&info, consent, "cancelled".to_string()));
        }
        // Fail closed: no access without a record the employee can read.
        self.record_access("session_start", &info, consent, None, "")
            .map_err(|err| {
                (
                    ERR_DENIED,
                    harness_core::fleet::redact::redact_secrets(&format!(
                        "the local access log cannot be written: {err}"
                    )),
                )
            })?;
        if self.host.is_some() {
            let _ = self.audit_tunnel("tunnel_open", &info);
        }
        Ok(Opened {
            stream,
            data_rx,
            inbound_unacked,
            outbound_rx,
            cancel_rx,
            info,
            consent,
            slot,
        })
    }

    fn audit_tunnel(&self, event: &str, info: &SessionInfo) -> std::io::Result<()> {
        if let Some(host) = self.host.as_deref() {
            host.audit
                .append(
                    event,
                    None,
                    json!({ "tunnel_id": info.tunnel_id, "port": info.port }),
                )
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    }

    pub(super) async fn handle_tunnel_open(self: &Arc<Self>, req: IncomingRequest) {
        match self.prepare_tunnel(req.params).await {
            Ok(opened) => {
                let reply = json!({
                    "tunnel_id": opened.info.tunnel_id,
                    "consent": opened.consent,
                });
                let _ = req.responder.ok(reply).await;
                tokio::spawn(Arc::clone(self).run_tunnel(opened));
            }
            Err((code, msg)) => {
                let _ = req.responder.err(code, msg).await;
            }
        }
    }

    async fn run_tunnel(self: Arc<Self>, opened: Opened) {
        let Opened {
            stream,
            mut data_rx,
            inbound_unacked,
            mut outbound_rx,
            mut cancel_rx,
            info,
            consent,
            slot,
        } = opened;
        let started = Instant::now();
        let desktop = is_desktop_port(info.port);
        let mut indicator = desktop
            .then(|| self.desktop.gate.session_started(&info))
            .flatten();
        let (mut tcp_read, mut tcp_write) = stream.into_split();
        let activity = std::sync::Mutex::new(Instant::now());
        let touch = || *activity.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();

        let upstream = async {
            let mut buf = vec![0u8; TUNNEL_CHUNK_BYTES];
            loop {
                let Ok(unacked) = outbound_rx
                    .wait_for(|n| *n < TUNNEL_CREDIT_WINDOW)
                    .await
                    .map(|n| *n)
                else {
                    return "closed".to_string();
                };
                let room = (TUNNEL_CREDIT_WINDOW - unacked).min(TUNNEL_CHUNK_BYTES as u64) as usize;
                let n = match tcp_read.read(&mut buf[..room]).await {
                    Ok(0) => return "local service closed the connection".to_string(),
                    Ok(n) => n,
                    Err(err) => {
                        return harness_core::fleet::redact::redact_secrets(&format!(
                            "local read failed: {err}"
                        ));
                    }
                };
                touch();
                if let Some(entry) = self.tunnels.lock().get(&info.tunnel_id) {
                    entry.outbound_unacked.send_modify(|v| *v += n as u64);
                }
                let payload = json!({ "tunnel_id": info.tunnel_id, "b64": b64_encode(&buf[..n]) });
                if self.rpc.notify(TUNNEL_DATA, payload).await.is_err() {
                    return "server connection lost".to_string();
                }
            }
        };
        let downstream = async {
            while let Some(data) = data_rx.recv().await {
                if let Err(err) = tcp_write.write_all(&data).await {
                    return harness_core::fleet::redact::redact_secrets(&format!(
                        "local write failed: {err}"
                    ));
                }
                touch();
                let n = data.len() as u64;
                inbound_unacked.fetch_sub(n, Ordering::SeqCst);
                let payload = json!({ "tunnel_id": info.tunnel_id, "bytes": n });
                if self.rpc.notify(TUNNEL_CREDIT, payload).await.is_err() {
                    return "server connection lost".to_string();
                }
            }
            "closed".to_string()
        };
        let limits = async {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let idle = activity.lock().unwrap_or_else(|p| p.into_inner()).elapsed();
                if idle >= Duration::from_secs(TUNNEL_IDLE_SECS) {
                    return "idle timeout".to_string();
                }
                if started.elapsed() >= Duration::from_secs(TUNNEL_MAX_LIFETIME_SECS) {
                    return "maximum lifetime reached".to_string();
                }
            }
        };
        // The indicator's "End" button.
        let user_end = async {
            if let Some(child) = indicator.as_mut()
                && child
                    .wait()
                    .await
                    .is_ok_and(|s| s.code() == Some(END_SESSION_EXIT_CODE))
            {
                return "ended by the local user".to_string();
            }
            std::future::pending().await
        };

        let reason = tokio::select! {
            biased;
            r = cancelled(&mut cancel_rx) => r,
            r = user_end => r,
            r = upstream => r,
            r = downstream => r,
            r = limits => r,
        };
        drop((tcp_read, tcp_write));
        if let Some(mut child) = indicator.take() {
            let _ = child.start_kill();
        }
        let duration = started.elapsed();
        if let Err(err) = self.record_access("session_end", &info, consent, Some(duration), &reason)
        {
            wlog!(self, error: "access log write failed: {err}");
        }
        let _ = self.audit_tunnel("tunnel_close", &info);
        let _ = self
            .rpc
            .notify(
                TUNNEL_CLOSE,
                json!({ "tunnel_id": info.tunnel_id, "reason": reason }),
            )
            .await;
        if desktop {
            self.desktop.gate.session_ended(&info, duration).await;
        }
        drop(slot);
    }

    /// `tunnel/data`, `tunnel/credit` and `tunnel/close` notifications from the server.
    pub(super) fn handle_tunnel_notification(&self, method: &str, params: Value) {
        match method {
            TUNNEL_DATA => {
                let Ok(p) = serde_json::from_value::<TunnelDataParams>(params) else {
                    return;
                };
                let overflow = {
                    let table = self.tunnels.lock();
                    let Some(entry) = table.get(&p.tunnel_id) else {
                        return;
                    };
                    match decode_tunnel_chunk(&p.b64) {
                        Some(data) => {
                            let n = data.len() as u64;
                            let total = entry.inbound_unacked.fetch_add(n, Ordering::SeqCst) + n;
                            total > TUNNEL_CREDIT_WINDOW || entry.data_tx.send(data).is_err()
                        }
                        None => true,
                    }
                };
                if overflow {
                    self.tunnels.cancel(&p.tunnel_id, "flow control violation");
                }
            }
            TUNNEL_CREDIT => {
                if let Ok(p) = serde_json::from_value::<TunnelCreditParams>(params)
                    && let Some(entry) = self.tunnels.lock().get(&p.tunnel_id)
                {
                    entry
                        .outbound_unacked
                        .send_modify(|v| *v = v.saturating_sub(p.bytes));
                }
            }
            TUNNEL_CLOSE => {
                if let Ok(p) = serde_json::from_value::<TunnelCloseParams>(params) {
                    let reason = if p.reason.is_empty() {
                        "closed by server"
                    } else {
                        &p.reason
                    };
                    self.tunnels.cancel(&p.tunnel_id, reason);
                }
            }
            _ => {}
        }
    }
}
