//! R2: single-use tunnel tickets and the browser VNC (noVNC) WebSocket relay.

use std::collections::VecDeque;
use std::io::{BufWriter, Write};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use futures_util::{SinkExt, StreamExt};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::admin::auth::AdminPrincipal;
use crate::admin::shell::TicketIssueError;
use crate::fleet::proto::{b64_encode, constant_time_eq};
use crate::fleet::tunnels::{TunnelEvent, TunnelHandle};

pub const TUNNEL_TICKET_TTL: Duration = Duration::from_secs(30);
const MAX_TICKETS: usize = 64;
const REVALIDATE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_RECORDING_BYTES: u64 = 256 * 1024 * 1024;
const RECORDING_RETENTION: Duration = Duration::from_secs(30 * 86_400);

pub enum TicketTarget {
    /// A tunnel already opened by `POST /api/tunnels`; closed if never attached.
    Attach(Box<TunnelHandle>),
    Vnc {
        record: bool,
    },
    Rdp,
}

pub struct TunnelGrant {
    pub principal: AdminPrincipal,
    pub session_sid: Option<String>,
    pub peer_ip: IpAddr,
    pub worker_id: String,
    pub port: u16,
    pub origin: String,
    pub target: TicketTarget,
}

struct Entry {
    secret: String,
    issued: Instant,
    grant: TunnelGrant,
}

/// Short-lived, single-use tickets bound to (user, worker, port, Origin).
pub struct TunnelTicketStore {
    ttl: Duration,
    entries: Mutex<Vec<Entry>>,
}

impl TunnelTicketStore {
    pub fn new() -> Self {
        Self::with_ttl(TUNNEL_TICKET_TTL)
    }

    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(Vec::new()),
        }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Drops expired tickets (and with them any unattached tunnel).
    pub fn expire(&self) {
        let expired: Vec<Entry> = {
            let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
            let (live, dead) = std::mem::take(&mut *entries)
                .into_iter()
                .partition(|e| e.issued.elapsed() < self.ttl);
            *entries = live;
            dead
        };
        drop(expired);
    }

    pub fn issue(&self, grant: TunnelGrant) -> Result<String, TicketIssueError> {
        self.expire();
        let mut raw = [0u8; 32];
        SystemRandom::new()
            .fill(&mut raw)
            .map_err(|_| TicketIssueError::RandomFailed("system rng failed".into()))?;
        // base64url without padding.
        let secret = b64_encode(&raw)
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_");
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if entries.len() >= MAX_TICKETS {
            return Err(TicketIssueError::CapacityReached);
        }
        entries.push(Entry {
            secret: secret.clone(),
            issued: Instant::now(),
            grant,
        });
        Ok(secret)
    }

    /// Consumes `ticket`. A matching ticket is burned even when it expired or the Origin differs.
    pub fn redeem(&self, ticket: &str, origin: &str) -> Option<TunnelGrant> {
        let entry = {
            let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
            let index = entries
                .iter()
                .position(|e| constant_time_eq(e.secret.as_bytes(), ticket.as_bytes()))?;
            entries.swap_remove(index)
        };
        (entry.issued.elapsed() < self.ttl
            && entry.grant.origin.eq_ignore_ascii_case(origin.trim()))
        .then_some(entry.grant)
    }
}

impl Default for TunnelTicketStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Optional raw RFB recording: records of `[direction u8][millis u64][len u32][bytes]`
/// (big endian). Only the screen stream (direction 0) is stored, never viewer input.
pub struct TunnelRecorder {
    file: BufWriter<std::fs::File>,
    started: Instant,
    written: u64,
}

impl TunnelRecorder {
    pub fn start(dir: &Path, tunnel_id: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        purge_old_recordings(dir, RECORDING_RETENTION);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(dir.join(format!("vnc-{tunnel_id}.vncrec")))?;
        Ok(Self {
            file: BufWriter::new(file),
            started: Instant::now(),
            written: 0,
        })
    }

    /// Fails once the size cap is reached so a "recorded" session never runs unrecorded.
    fn record(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.written += data.len() as u64;
        if self.written > MAX_RECORDING_BYTES {
            return Err(std::io::Error::other("recording size limit reached"));
        }
        self.file.write_all(&[0])?;
        self.file
            .write_all(&(self.started.elapsed().as_millis() as u64).to_be_bytes())?;
        self.file.write_all(&(data.len() as u32).to_be_bytes())?;
        self.file.write_all(data)
    }
}

fn purge_old_recordings(dir: &Path, retention: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > retention);
        if old && path.extension().is_some_and(|e| e == "vncrec") {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Relays binary WebSocket frames <-> tunnel data until either side ends. Returns the reason.
pub async fn relay_binary_ws<S>(
    ws: &mut WebSocketStream<S>,
    tunnel: &mut TunnelHandle,
    mut recorder: Option<TunnelRecorder>,
    still_valid: impl Fn() -> bool,
) -> String
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Browser frames waiting for worker credit; the socket is not read while any are queued.
    let mut pending: VecDeque<u8> = VecDeque::new();
    let mut tick = tokio::time::interval(REVALIDATE_INTERVAL);
    let reason = loop {
        while !pending.is_empty() {
            let n = tunnel.allowance().min(pending.len());
            if n == 0 {
                break;
            }
            let chunk: Vec<u8> = pending.drain(..n).collect();
            if !tunnel.send(&chunk) {
                break;
            }
        }
        tokio::select! {
            event = tunnel.events.recv() => match event {
                Some(TunnelEvent::Data(data)) => {
                    let n = data.len() as u64;
                    if let Some(rec) = recorder.as_mut()
                        && let Err(err) = rec.record(&data)
                    {
                        break format!("recording failed: {err}");
                    }
                    if ws.send(Message::Binary(data.into())).await.is_err() {
                        break "viewer disconnected".to_string();
                    }
                    tunnel.credit(n);
                }
                Some(TunnelEvent::Credit(_)) => {}
                Some(TunnelEvent::Closed(reason)) => break reason,
                None => break "tunnel closed".to_string(),
            },
            message = ws.next(), if pending.is_empty() => match message {
                Some(Ok(Message::Binary(data))) => pending.extend(data.iter()),
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Text(_))) => break "only binary frames are allowed".to_string(),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                    break "viewer disconnected".to_string();
                }
            },
            _ = tick.tick() => {
                if !still_valid() {
                    break "credential revoked".to_string();
                }
            }
        }
    };
    if let Some(mut rec) = recorder {
        let _ = rec.file.flush();
    }
    reason
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::tokens::AdminLevel;

    fn grant(origin: &str) -> TunnelGrant {
        TunnelGrant {
            principal: AdminPrincipal {
                level: AdminLevel::Admin,
                token_id: "cli:admin".into(),
                token_name: "cli".into(),
            },
            session_sid: None,
            peer_ip: IpAddr::from([127, 0, 0, 1]),
            worker_id: "w1".into(),
            port: 5900,
            origin: origin.into(),
            target: TicketTarget::Vnc { record: false },
        }
    }

    #[test]
    fn tickets_are_single_use_origin_bound_and_expire() {
        let store = TunnelTicketStore::new();
        let ticket = store.issue(grant("https://panel")).unwrap();
        assert_eq!(ticket.len(), 43);
        assert!(!ticket.contains(['+', '/', '=']));
        let got = store.redeem(&ticket, "https://panel").unwrap();
        assert_eq!((got.worker_id.as_str(), got.port), ("w1", 5900));
        assert!(store.redeem(&ticket, "https://panel").is_none(), "replay");

        let ticket = store.issue(grant("https://panel")).unwrap();
        assert!(store.redeem(&ticket, "https://evil").is_none());
        assert!(store.redeem(&ticket, "https://panel").is_none(), "burned");

        let short = TunnelTicketStore::with_ttl(Duration::from_millis(5));
        let ticket = short.issue(grant("o")).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        assert!(short.redeem(&ticket, "o").is_none());
    }

    #[test]
    fn recordings_are_private_and_purged() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = TunnelRecorder::start(dir.path(), "tn-1").unwrap();
        rec.record(b"abc").unwrap();
        rec.file.flush().unwrap();
        let path = dir.path().join("vnc-tn-1.vncrec");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 1 + 8 + 4 + 3);
        std::thread::sleep(Duration::from_millis(20));
        purge_old_recordings(dir.path(), Duration::from_millis(5));
        assert!(!path.exists());
    }
}
