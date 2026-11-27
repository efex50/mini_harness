use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};

use crate::admin::auth::AdminPrincipal;
use crate::admin::http::HttpRequest;
use crate::fleet::proto::{b64_decode, b64_encode, constant_time_eq, random_hex_secure};
use crate::fleet::tokens::AdminLevel;

pub const DEFAULT_TICKET_TTL: Duration = Duration::from_secs(30);
pub const MAX_OUTSTANDING_TICKETS: usize = 64;
pub const TICKET_SECRET_BYTES: usize = 32;
pub const DEFAULT_SHELL_COLS: u16 = 80;
pub const DEFAULT_SHELL_ROWS: u16 = 24;
pub const MAX_SHELL_DIM: u16 = 1000;
pub const MAX_WS_FRAME_BYTES: usize = 64 * 1024;
const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Clamps a terminal dimension (`cols` or `rows`) into `1..=1000`.
pub fn clamp_shell_dim(val: u16) -> u16 {
    val.clamp(1, MAX_SHELL_DIM)
}

/// Clamps a JSON/query integer terminal dimension into `1..=1000`.
pub fn clamp_shell_dim_u64(val: u64) -> u16 {
    u16::try_from(val.clamp(1, u64::from(MAX_SHELL_DIM))).unwrap_or(MAX_SHELL_DIM)
}

/// Validates a remote shell identifier (`s-` followed by ASCII digits, max 32 bytes).
pub fn is_valid_shell_id(id: &str) -> bool {
    id.len() <= 32
        && id
            .strip_prefix("s-")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Operation requested by a single-use WebSocket shell ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellTicketMode {
    Open,
    Reattach(String),
    Shadow(String),
}

/// Authorization grant returned when redeeming a single-use WebSocket shell ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketGrant {
    pub worker_id: String,
    pub principal_token_id: String,
    pub principal_token_name: String,
    pub principal_level: AdminLevel,
    pub session_sid: Option<String>,
    pub peer_ip: IpAddr,
    pub cols: u16,
    pub rows: u16,
    pub record: bool,
    pub mode: ShellTicketMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketIssueError {
    CapacityReached,
    RandomFailed(String),
}

struct TicketEntry {
    secret: String,
    issued_at: Instant,
    grant: TicketGrant,
}

impl TicketEntry {
    fn is_expired(&self, now: Instant, ttl: Duration) -> bool {
        now.saturating_duration_since(self.issued_at) >= ttl
    }
}

/// In-memory store of short-lived, single-use WebSocket shell tickets.
pub struct ShellTicketStore {
    ttl: Duration,
    max_outstanding: usize,
    entries: Mutex<Vec<TicketEntry>>,
}

impl Default for ShellTicketStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ShellTicketStore {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_TICKET_TTL, MAX_OUTSTANDING_TICKETS)
    }

    pub fn with_ttl(ttl: Duration) -> Self {
        Self::with_limits(ttl, MAX_OUTSTANDING_TICKETS)
    }

    pub fn with_limits(ttl: Duration, max_outstanding: usize) -> Self {
        Self {
            ttl,
            max_outstanding,
            entries: Mutex::new(Vec::new()),
        }
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl.as_secs()
    }

    /// Issues a single-use ticket bound to `worker_id` and the caller's principal/session.
    ///
    /// Evicts expired entries first; returns [`TicketIssueError::CapacityReached`] if still full.
    #[allow(clippy::too_many_arguments)]
    pub fn issue(
        &self,
        worker_id: &str,
        principal: &AdminPrincipal,
        session_sid: Option<String>,
        peer_ip: IpAddr,
        cols: u16,
        rows: u16,
        record: bool,
        mode: ShellTicketMode,
    ) -> Result<String, TicketIssueError> {
        let now = Instant::now();
        let mut entries = self.entries.lock().expect("shell tickets lock poisoned");
        entries.retain(|e| !e.is_expired(now, self.ttl));
        if entries.len() >= self.max_outstanding {
            return Err(TicketIssueError::CapacityReached);
        }

        let secret = random_hex_secure(TICKET_SECRET_BYTES)
            .map_err(|err| TicketIssueError::RandomFailed(format!("{err:#}")))?;

        entries.push(TicketEntry {
            secret: secret.clone(),
            issued_at: now,
            grant: TicketGrant {
                worker_id: worker_id.to_string(),
                principal_token_id: principal.token_id.clone(),
                principal_token_name: principal.token_name.clone(),
                principal_level: principal.level,
                session_sid,
                peer_ip,
                cols: clamp_shell_dim(cols),
                rows: clamp_shell_dim(rows),
                record,
                mode,
            },
        });
        Ok(secret)
    }

    /// Atomically redeems and removes `ticket` for `worker_id`.
    ///
    /// Any matching ticket is removed immediately on lookup (single-use even on failure:
    /// expired or bound to a different worker).
    pub fn redeem(&self, ticket: &str, worker_id: &str) -> Option<TicketGrant> {
        if ticket.is_empty() {
            return None;
        }
        let now = Instant::now();
        let mut entries = self.entries.lock().expect("shell tickets lock poisoned");

        let mut matched_idx: Option<usize> = None;
        for (idx, entry) in entries.iter().enumerate() {
            if constant_time_eq(entry.secret.as_bytes(), ticket.as_bytes()) {
                matched_idx = Some(idx);
            }
        }

        let removed = matched_idx.map(|idx| entries.swap_remove(idx));
        entries.retain(|e| !e.is_expired(now, self.ttl));

        let entry = removed?;
        if entry.is_expired(now, self.ttl) || entry.grant.worker_id != worker_id {
            return None;
        }
        Some(entry.grant)
    }
}

/// Validates RFC 6455 WebSocket upgrade request headers and returns the trimmed `Sec-WebSocket-Key`.
pub fn validate_ws_upgrade_headers(req: &HttpRequest) -> Result<String, &'static str> {
    let has_upgrade = req
        .headers_all("upgrade")
        .into_iter()
        .any(|v| v.trim().eq_ignore_ascii_case("websocket"));
    if !has_upgrade {
        return Err("missing or invalid Upgrade header");
    }

    let has_conn_upgrade = req.headers_all("connection").into_iter().any(|hdr| {
        hdr.split(',')
            .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
    });
    if !has_conn_upgrade {
        return Err("missing or invalid Connection header");
    }

    let version_ok = req
        .header("sec-websocket-version")
        .is_some_and(|v| v.trim() == "13");
    if !version_ok {
        return Err("missing or unsupported Sec-WebSocket-Version");
    }

    let Some(key_raw) = req.header("sec-websocket-key") else {
        return Err("missing Sec-WebSocket-Key header");
    };
    let key = key_raw.trim();
    let Some(decoded) = b64_decode(key) else {
        return Err("invalid Sec-WebSocket-Key header");
    };
    if decoded.len() != 16 {
        return Err("Sec-WebSocket-Key must decode to 16 bytes");
    }

    Ok(key.to_string())
}

/// Computes `Sec-WebSocket-Accept` per RFC 6455 Section 4.2.2.
pub fn compute_websocket_accept(key: &str) -> String {
    let mut material = Vec::with_capacity(key.len() + WS_ACCEPT_GUID.len());
    material.extend_from_slice(key.as_bytes());
    material.extend_from_slice(WS_ACCEPT_GUID.as_bytes());
    let hash = digest(&SHA1_FOR_LEGACY_USE_ONLY, &material);
    b64_encode(hash.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn admin_principal() -> AdminPrincipal {
        AdminPrincipal {
            level: AdminLevel::Admin,
            token_id: "cli:admin".to_string(),
            token_name: "CLI --admin-token".to_string(),
        }
    }

    #[test]
    fn rfc6455_websocket_accept_vector() {
        assert_eq!(
            compute_websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn ticket_issue_and_single_use_redeem() {
        let store = ShellTicketStore::new();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let p = admin_principal();

        let ticket = store
            .issue(
                "w1",
                &p,
                Some("sid-1".to_string()),
                ip,
                120,
                40,
                true,
                ShellTicketMode::Open,
            )
            .unwrap();
        assert_eq!(ticket.len(), TICKET_SECRET_BYTES * 2);

        let grant = store.redeem(&ticket, "w1").expect("valid ticket");
        assert_eq!(grant.worker_id, "w1");
        assert_eq!(grant.principal_token_id, "cli:admin");
        assert_eq!(grant.session_sid.as_deref(), Some("sid-1"));
        assert_eq!(grant.cols, 120);
        assert_eq!(grant.rows, 40);
        assert!(grant.record);
        assert_eq!(grant.mode, ShellTicketMode::Open);

        // Replay must fail.
        assert!(store.redeem(&ticket, "w1").is_none());
    }

    #[test]
    fn ticket_mode_roundtrip_and_shell_id_validation() {
        let store = ShellTicketStore::new();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let p = admin_principal();

        for mode in [
            ShellTicketMode::Open,
            ShellTicketMode::Reattach("s-12".to_string()),
            ShellTicketMode::Shadow("s-999".to_string()),
        ] {
            let t = store
                .issue("w1", &p, None, ip, 80, 24, false, mode.clone())
                .unwrap();
            let grant = store.redeem(&t, "w1").unwrap();
            assert_eq!(grant.mode, mode);
        }

        assert!(is_valid_shell_id("s-1"));
        assert!(is_valid_shell_id("s-1234567890"));
        assert!(!is_valid_shell_id("s-"));
        assert!(!is_valid_shell_id("123"));
        assert!(!is_valid_shell_id("s-12a"));
        assert!(!is_valid_shell_id(&format!("s-{}", "1".repeat(31))));
        assert!(is_valid_shell_id(&format!("s-{}", "1".repeat(30))));
    }

    #[test]
    fn ticket_wrong_worker_burns_ticket_atomically() {
        let store = ShellTicketStore::new();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let p = admin_principal();

        let ticket = store
            .issue(
                "worker-a",
                &p,
                None,
                ip,
                80,
                24,
                false,
                ShellTicketMode::Open,
            )
            .unwrap();
        // Wrong worker -> rejected AND consumed.
        assert!(store.redeem(&ticket, "worker-b").is_none());
        // Subsequent attempt even with the right worker must also fail.
        assert!(store.redeem(&ticket, "worker-a").is_none());
    }

    #[test]
    fn ticket_expires_and_evicts_before_capacity_error() {
        let store = ShellTicketStore::with_limits(Duration::from_millis(20), 2);
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let p = admin_principal();

        let t1 = store
            .issue("w1", &p, None, ip, 80, 24, true, ShellTicketMode::Open)
            .unwrap();
        let t2 = store
            .issue("w2", &p, None, ip, 80, 24, true, ShellTicketMode::Open)
            .unwrap();
        // Store is full while neither has expired.
        assert_eq!(
            store.issue("w3", &p, None, ip, 80, 24, true, ShellTicketMode::Open),
            Err(TicketIssueError::CapacityReached)
        );

        std::thread::sleep(Duration::from_millis(35));
        // Expired tickets cannot be redeemed.
        assert!(store.redeem(&t1, "w1").is_none());
        // Issuing after expiry evicts remaining expired entries and succeeds.
        let t3 = store
            .issue("w3", &p, None, ip, 0, 5000, false, ShellTicketMode::Open)
            .unwrap();
        let grant = store.redeem(&t3, "w3").unwrap();
        assert_eq!(grant.cols, 1);
        assert_eq!(grant.rows, 1000);
        assert!(!grant.record);
        assert!(store.redeem(&t2, "w2").is_none());
    }

    #[test]
    fn ws_upgrade_header_validation() {
        let make = |headers: Vec<(&str, &str)>| HttpRequest {
            method: "GET".to_string(),
            raw_target: "/api/workers/w1/shell".to_string(),
            path: "/api/workers/w1/shell".to_string(),
            query: None,
            version: "HTTP/1.1".to_string(),
            headers: headers
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Vec::new(),
        };

        let valid = make(vec![
            ("Host", "127.0.0.1:7879"),
            ("Upgrade", "WebSocket"),
            ("Connection", "keep-alive, Upgrade"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ]);
        assert_eq!(
            validate_ws_upgrade_headers(&valid).unwrap(),
            "dGhlIHNhbXBsZSBub25jZQ=="
        );

        assert!(
            validate_ws_upgrade_headers(&make(vec![
                ("Connection", "Upgrade"),
                ("Sec-WebSocket-Version", "13"),
                ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ]))
            .is_err()
        );
        assert!(
            validate_ws_upgrade_headers(&make(vec![
                ("Upgrade", "websocket"),
                ("Connection", "keep-alive"),
                ("Sec-WebSocket-Version", "13"),
                ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ]))
            .is_err()
        );
        assert!(
            validate_ws_upgrade_headers(&make(vec![
                ("Upgrade", "websocket"),
                ("Connection", "Upgrade"),
                ("Sec-WebSocket-Version", "12"),
                ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ]))
            .is_err()
        );
        // Short key (not 16 bytes decoded).
        assert!(
            validate_ws_upgrade_headers(&make(vec![
                ("Upgrade", "websocket"),
                ("Connection", "Upgrade"),
                ("Sec-WebSocket-Version", "13"),
                ("Sec-WebSocket-Key", "Zm9v"),
            ]))
            .is_err()
        );
    }
}
