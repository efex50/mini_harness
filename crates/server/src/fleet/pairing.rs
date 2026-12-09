//! In-memory pending device-pairing store for `worker --pair` (Phase 4d).
//!
//! Security invariants:
//! - Private keys are NEVER stored here; only the worker's Ed25519 public key (base64)
//!   and its SHA-256 fingerprint are retained.
//! - Global cap (`PAIR_MAX_PENDING = 5`) and per-IP cap (`PAIR_MAX_PENDING_PER_IP = 2`)
//!   prevent unauthenticated connection floods from exhausting slots.
//! - Code and fingerprint comparisons use `constant_time_eq`.
//! - A code or fingerprint mismatch NEVER removes/burns a pending entry.
//! - Taking an entry removes it atomically so each pairing request is single-use.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::fleet::proto::{
    PAIR_MAX_PENDING, PAIR_MAX_PENDING_PER_IP, constant_time_eq, generate_pair_code,
    normalize_pair_code, random_hex_secure,
};

/// Admin decision delivered to a waiting `worker --pair` connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairDecision {
    Approved {
        worker_id: String,
        approved_tags: Vec<String>,
    },
    Denied {
        by: String,
        source: String,
    },
}

/// Public view of a pending device pairing request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingView {
    pub id: String,
    pub pair_code: String,
    pub fingerprint: String,
    pub worker_name: Option<String>,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub peer: String,
    pub tags: Vec<String>,
    pub created_at: u64,
    pub expires_at: u64,
}

/// Masks a pair code for HTTP listings: `****` plus its last two characters. The full code is
/// read from the worker's own screen and typed by the approving human.
pub fn pair_code_hint(code: &str) -> String {
    let tail: Vec<char> = code.chars().rev().take(2).collect();
    format!("****{}", tail.into_iter().rev().collect::<String>())
}

/// HTTP/Web view of a pending pairing: like [`PairingView`] but without the plaintext
/// `pair_code` (only [`pair_code_hint`]). Never add the full code here.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PairingPublicView {
    pub id: String,
    pub pair_code_hint: String,
    pub fingerprint: String,
    pub worker_name: Option<String>,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub peer: String,
    pub tags: Vec<String>,
    pub created_at: u64,
    pub expires_at: u64,
}

impl PairingView {
    /// The masked view for HTTP list responses (Telegram keeps using the full view).
    pub fn public(&self) -> PairingPublicView {
        PairingPublicView {
            id: self.id.clone(),
            pair_code_hint: pair_code_hint(&self.pair_code),
            fingerprint: self.fingerprint.clone(),
            worker_name: self.worker_name.clone(),
            hostname: self.hostname.clone(),
            os: self.os.clone(),
            arch: self.arch.clone(),
            peer: self.peer.clone(),
            tags: self.tags.clone(),
            created_at: self.created_at,
            expires_at: self.expires_at,
        }
    }
}

/// Parameters required to create a pending pairing entry.
#[derive(Debug, Clone)]
pub struct CreatePairingParams {
    pub pubkey_b64: String,
    pub fingerprint: String,
    pub worker_name: Option<String>,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub peer: SocketAddr,
    pub tags: Vec<String>,
}

/// Result of creating a pending pairing entry.
pub struct CreatedPairing {
    pub view: PairingView,
    pub decision_rx: oneshot::Receiver<PairDecision>,
}

/// Pending pairing entry stored in [`PairingStore`] and returned upon single-use take.
pub struct PendingPairing {
    pub id: String,
    pub pair_code: String,
    pub pair_code_canonical: String,
    pub pubkey_b64: String,
    pub fingerprint: String,
    pub worker_name: Option<String>,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub peer: SocketAddr,
    pub tags: Vec<String>,
    pub created_at: u64,
    pub expires_at: u64,
    pub decision_tx: oneshot::Sender<PairDecision>,
}

impl PendingPairing {
    pub fn view(&self) -> PairingView {
        PairingView {
            id: self.id.clone(),
            pair_code: self.pair_code.clone(),
            fingerprint: self.fingerprint.clone(),
            worker_name: self.worker_name.clone(),
            hostname: self.hostname.clone(),
            os: self.os.clone(),
            arch: self.arch.clone(),
            peer: self.peer.to_string(),
            tags: self.tags.clone(),
            created_at: self.created_at,
            expires_at: self.expires_at,
        }
    }
}

/// Error returned when a new pairing request cannot be accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairCreateError {
    CapacityFull,
    PerIpCapacityFull,
    AlreadyPending,
    RngFailed(String),
}

impl fmt::Display for PairCreateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapacityFull => write!(f, "pending pairing queue is full"),
            Self::PerIpCapacityFull => {
                write!(f, "too many pending pairing requests from this IP")
            }
            Self::AlreadyPending => {
                write!(
                    f,
                    "a pairing request for this public key is already pending"
                )
            }
            Self::RngFailed(msg) => write!(f, "random generation failed: {msg}"),
        }
    }
}

impl std::error::Error for PairCreateError {}

/// Error returned when resolving (approving/denying) a pending pairing request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairResolveError {
    NotFound,
    Expired,
    CodeMismatch,
    FingerprintMismatch,
    WorkerDisconnected,
}

impl fmt::Display for PairResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "pairing request not found"),
            Self::Expired => write!(f, "pairing request has expired"),
            Self::CodeMismatch => write!(f, "pairing code does not match"),
            Self::FingerprintMismatch => write!(f, "public key fingerprint does not match"),
            Self::WorkerDisconnected => write!(f, "worker disconnected before decision"),
        }
    }
}

impl std::error::Error for PairResolveError {}

/// Thread-safe in-memory store for pending device-pairing requests.
#[derive(Default)]
pub struct PairingStore {
    entries: Mutex<HashMap<String, PendingPairing>>,
}

impl PairingStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks whether `ip` and `pubkey_b64` may open a new pending pairing request.
    /// Sweeps expired entries first.
    pub fn has_capacity_for_ip(&self, ip: IpAddr, pubkey_b64: &str) -> Result<(), PairCreateError> {
        self.has_capacity_for_ip_at(ip, pubkey_b64, now_unix_secs())
    }

    pub fn has_capacity_for_ip_at(
        &self,
        ip: IpAddr,
        pubkey_b64: &str,
        now: u64,
    ) -> Result<(), PairCreateError> {
        let mut map = self.entries.lock().expect("pairing store lock poisoned");
        sweep_map(&mut map, now);
        check_capacity_locked(&map, ip, pubkey_b64)
    }

    /// Creates and stores a new pending pairing entry with `ttl_secs` lifetime.
    pub fn create(
        &self,
        params: CreatePairingParams,
        ttl_secs: u64,
    ) -> Result<CreatedPairing, PairCreateError> {
        self.create_at(params, ttl_secs, now_unix_secs())
    }

    pub fn create_at(
        &self,
        params: CreatePairingParams,
        ttl_secs: u64,
        now: u64,
    ) -> Result<CreatedPairing, PairCreateError> {
        let mut map = self.entries.lock().expect("pairing store lock poisoned");
        sweep_map(&mut map, now);
        check_capacity_locked(&map, params.peer.ip(), &params.pubkey_b64)?;

        let mut id = None;
        for _ in 0..16 {
            let hex =
                random_hex_secure(4).map_err(|e| PairCreateError::RngFailed(e.to_string()))?;
            let candidate = format!("pr_{hex}");
            if !map.contains_key(&candidate) {
                id = Some(candidate);
                break;
            }
        }
        let id = id.ok_or_else(|| {
            PairCreateError::RngFailed("failed to allocate unique pairing id".to_string())
        })?;

        let mut pair_code = None;
        for _ in 0..16 {
            let code =
                generate_pair_code().map_err(|e| PairCreateError::RngFailed(e.to_string()))?;
            let canonical = normalize_pair_code(&code).ok_or_else(|| {
                PairCreateError::RngFailed("generated pair code failed normalization".to_string())
            })?;
            let dup = map
                .values()
                .any(|e| constant_time_eq(e.pair_code_canonical.as_bytes(), canonical.as_bytes()));
            if !dup {
                pair_code = Some((code, canonical));
                break;
            }
        }
        let (pair_code, pair_code_canonical) = pair_code.ok_or_else(|| {
            PairCreateError::RngFailed("failed to allocate unique pairing code".to_string())
        })?;

        let (decision_tx, decision_rx) = oneshot::channel();
        let expires_at = now.saturating_add(ttl_secs);
        let entry = PendingPairing {
            id: id.clone(),
            pair_code,
            pair_code_canonical,
            pubkey_b64: params.pubkey_b64,
            fingerprint: params.fingerprint,
            worker_name: params.worker_name,
            hostname: params.hostname,
            os: params.os,
            arch: params.arch,
            version: params.version,
            peer: params.peer,
            tags: params.tags,
            created_at: now,
            expires_at,
            decision_tx,
        };
        let view = entry.view();
        map.insert(id, entry);
        Ok(CreatedPairing { view, decision_rx })
    }

    /// Lists all active (non-expired) pending pairings sorted by `created_at` then `id`.
    pub fn list(&self) -> Vec<PairingView> {
        self.list_at(now_unix_secs())
    }

    pub fn list_at(&self, now: u64) -> Vec<PairingView> {
        let mut map = self.entries.lock().expect("pairing store lock poisoned");
        sweep_map(&mut map, now);
        let mut views: Vec<PairingView> = map.values().map(PendingPairing::view).collect();
        views.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        views
    }

    /// Returns the count of currently active (non-expired) pending pairings.
    pub fn pending_count(&self) -> usize {
        self.pending_count_at(now_unix_secs())
    }

    pub fn pending_count_at(&self, now: u64) -> usize {
        let mut map = self.entries.lock().expect("pairing store lock poisoned");
        sweep_map(&mut map, now);
        map.len()
    }

    /// Removes a pending pairing by `id` if present (e.g., on worker disconnect).
    pub fn cancel_if_present(&self, id: &str) -> Option<PairingView> {
        let mut map = self.entries.lock().expect("pairing store lock poisoned");
        map.remove(id).map(|e| e.view())
    }

    /// Removes an expired pairing by `id` if still present.
    pub fn expire_if_present(&self, id: &str) -> Option<PairingView> {
        let mut map = self.entries.lock().expect("pairing store lock poisoned");
        map.remove(id).map(|e| e.view())
    }

    /// Sweeps all expired entries and returns their views.
    pub fn sweep_expired(&self) -> Vec<PairingView> {
        self.sweep_expired_at(now_unix_secs())
    }

    pub fn sweep_expired_at(&self, now: u64) -> Vec<PairingView> {
        let mut map = self.entries.lock().expect("pairing store lock poisoned");
        sweep_map(&mut map, now)
    }

    /// Atomically verifies `expected_code` and `expected_fingerprint` (without removing on
    /// mismatch) and takes the entry by `id`.
    pub fn take_by_id(
        &self,
        id: &str,
        expected_code: Option<&str>,
        expected_fingerprint: Option<&str>,
    ) -> Result<PendingPairing, PairResolveError> {
        self.take_by_id_at(id, expected_code, expected_fingerprint, now_unix_secs())
    }

    pub fn take_by_id_at(
        &self,
        id: &str,
        expected_code: Option<&str>,
        expected_fingerprint: Option<&str>,
        now: u64,
    ) -> Result<PendingPairing, PairResolveError> {
        let mut map = self.entries.lock().expect("pairing store lock poisoned");
        let target_expired = map.get(id).is_some_and(|e| e.expires_at <= now);
        sweep_map(&mut map, now);
        if target_expired {
            return Err(PairResolveError::Expired);
        }
        let Some(entry) = map.get(id) else {
            return Err(PairResolveError::NotFound);
        };
        if entry.decision_tx.is_closed() {
            map.remove(id);
            return Err(PairResolveError::WorkerDisconnected);
        }
        if let Some(raw_code) = expected_code {
            let Some(norm) = normalize_pair_code(raw_code) else {
                return Err(PairResolveError::CodeMismatch);
            };
            if !constant_time_eq(entry.pair_code_canonical.as_bytes(), norm.as_bytes()) {
                return Err(PairResolveError::CodeMismatch);
            }
        }
        if let Some(fp) = expected_fingerprint
            && !constant_time_eq(entry.fingerprint.as_bytes(), fp.trim().as_bytes())
        {
            return Err(PairResolveError::FingerprintMismatch);
        }
        Ok(map.remove(id).expect("entry present"))
    }

    /// Scans all non-expired entries with `constant_time_eq` for `raw_code`, verifies
    /// `expected_fingerprint` and worker connectedness without removing on mismatch, and takes it.
    pub fn take_by_code(
        &self,
        raw_code: &str,
        expected_fingerprint: Option<&str>,
    ) -> Result<PendingPairing, PairResolveError> {
        self.take_by_code_at(raw_code, expected_fingerprint, now_unix_secs())
    }

    pub fn take_by_code_at(
        &self,
        raw_code: &str,
        expected_fingerprint: Option<&str>,
        now: u64,
    ) -> Result<PendingPairing, PairResolveError> {
        let Some(norm) = normalize_pair_code(raw_code) else {
            return Err(PairResolveError::CodeMismatch);
        };
        let mut map = self.entries.lock().expect("pairing store lock poisoned");
        sweep_map(&mut map, now);

        // Scan every non-expired entry with constant-time comparison.
        let mut matched_id: Option<String> = None;
        for (id, entry) in map.iter() {
            if constant_time_eq(entry.pair_code_canonical.as_bytes(), norm.as_bytes()) {
                matched_id = Some(id.clone());
            }
        }
        let Some(id) = matched_id else {
            return Err(PairResolveError::NotFound);
        };
        let entry = map.get(&id).expect("matched entry present");
        if entry.decision_tx.is_closed() {
            map.remove(&id);
            return Err(PairResolveError::WorkerDisconnected);
        }
        if let Some(fp) = expected_fingerprint
            && !constant_time_eq(entry.fingerprint.as_bytes(), fp.trim().as_bytes())
        {
            return Err(PairResolveError::FingerprintMismatch);
        }
        Ok(map.remove(&id).expect("matched entry present"))
    }
}

fn check_capacity_locked(
    map: &HashMap<String, PendingPairing>,
    ip: IpAddr,
    pubkey_b64: &str,
) -> Result<(), PairCreateError> {
    if map
        .values()
        .any(|e| constant_time_eq(e.pubkey_b64.as_bytes(), pubkey_b64.as_bytes()))
    {
        return Err(PairCreateError::AlreadyPending);
    }
    if map.len() >= PAIR_MAX_PENDING {
        return Err(PairCreateError::CapacityFull);
    }
    let per_ip = map.values().filter(|e| e.peer.ip() == ip).count();
    if per_ip >= PAIR_MAX_PENDING_PER_IP {
        return Err(PairCreateError::PerIpCapacityFull);
    }
    Ok(())
}

fn sweep_map(map: &mut HashMap<String, PendingPairing>, now: u64) -> Vec<PairingView> {
    let expired_ids: Vec<String> = map
        .iter()
        .filter_map(|(id, e)| (e.expires_at <= now).then(|| id.clone()))
        .collect();
    let mut removed = Vec::with_capacity(expired_ids.len());
    for id in expired_ids {
        if let Some(entry) = map.remove(&id) {
            removed.push(entry.view());
        }
    }
    removed
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(ip: &str, pubkey: &str, fp: &str) -> CreatePairingParams {
        CreatePairingParams {
            pubkey_b64: pubkey.to_string(),
            fingerprint: fp.to_string(),
            worker_name: Some("box".to_string()),
            hostname: "host-1".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            version: "0.1.0".to_string(),
            peer: format!("{ip}:40000").parse().unwrap(),
            tags: vec!["gpu".to_string()],
        }
    }

    #[test]
    fn enforces_global_cap_per_ip_cap_and_duplicate_pubkey() {
        let store = PairingStore::new();
        let now = 1_000;

        // Per-IP cap = 2.
        let c1 = store
            .create_at(params("10.0.0.1", "pk-1", "fp-1"), 600, now)
            .unwrap();
        let _c2 = store
            .create_at(params("10.0.0.1", "pk-2", "fp-2"), 600, now)
            .unwrap();
        assert_eq!(
            store
                .has_capacity_for_ip_at("10.0.0.1".parse().unwrap(), "pk-3", now)
                .unwrap_err(),
            PairCreateError::PerIpCapacityFull
        );
        // Duplicate pubkey rejected even from a different IP.
        assert_eq!(
            store
                .create_at(params("10.0.0.2", "pk-1", "fp-1"), 600, now)
                .err(),
            Some(PairCreateError::AlreadyPending)
        );

        // Fill remaining global slots (global cap = 5) from other IPs.
        let _c3 = store
            .create_at(params("10.0.0.2", "pk-3", "fp-3"), 600, now)
            .unwrap();
        let _c4 = store
            .create_at(params("10.0.0.2", "pk-4", "fp-4"), 600, now)
            .unwrap();
        let _c5 = store
            .create_at(params("10.0.0.3", "pk-5", "fp-5"), 600, now)
            .unwrap();
        assert_eq!(store.pending_count_at(now), PAIR_MAX_PENDING);
        assert_eq!(
            store
                .create_at(params("10.0.0.4", "pk-6", "fp-6"), 600, now)
                .err(),
            Some(PairCreateError::CapacityFull)
        );

        // Cancelling frees a slot.
        assert!(store.cancel_if_present(&c1.view.id).is_some());
        assert_eq!(store.pending_count_at(now), PAIR_MAX_PENDING - 1);
    }

    #[test]
    fn expiry_sweep_frees_slots_and_reports_expired_on_take() {
        let store = PairingStore::new();
        let created = store
            .create_at(params("10.0.0.1", "pk-1", "fp-1"), 60, 1_000)
            .unwrap();
        assert_eq!(store.pending_count_at(1_059), 1);

        // Taking by ID right after expiry returns Expired and removes it.
        assert_eq!(
            store
                .take_by_id_at(&created.view.id, None, None, 1_060)
                .err(),
            Some(PairResolveError::Expired)
        );
        assert_eq!(store.pending_count_at(1_060), 0);

        // Sweeping expired entries returns their views and frees capacity.
        let c2 = store
            .create_at(params("10.0.0.1", "pk-2", "fp-2"), 30, 2_000)
            .unwrap();
        let swept = store.sweep_expired_at(2_030);
        assert_eq!(swept.len(), 1);
        assert_eq!(swept[0].id, c2.view.id);
        assert_eq!(store.pending_count_at(2_030), 0);
    }

    #[test]
    fn mismatch_does_not_burn_slot_and_take_is_single_use() {
        let store = PairingStore::new();
        let now = 1_000;
        let created = store
            .create_at(params("10.0.0.1", "pk-1", "fp-expected"), 600, now)
            .unwrap();
        let id = created.view.id.clone();
        let code = created.view.pair_code.clone();

        // Wrong code does NOT burn slot.
        assert_eq!(
            store
                .take_by_id_at(&id, Some("0000-0000"), Some("fp-expected"), now)
                .err(),
            Some(PairResolveError::CodeMismatch)
        );
        // Wrong fingerprint does NOT burn slot.
        assert_eq!(
            store
                .take_by_id_at(&id, Some(&code), Some("fp-wrong"), now)
                .err(),
            Some(PairResolveError::FingerprintMismatch)
        );
        // Wrong fingerprint on take_by_code does NOT burn slot either.
        assert_eq!(
            store.take_by_code_at(&code, Some("fp-wrong"), now).err(),
            Some(PairResolveError::FingerprintMismatch)
        );
        assert_eq!(store.pending_count_at(now), 1);

        // Correct code (even lowercase without hyphen) + fingerprint succeeds once.
        let lowered = code.replace('-', "").to_ascii_lowercase();
        let taken = store
            .take_by_code_at(&lowered, Some("fp-expected"), now)
            .unwrap();
        assert_eq!(taken.id, id);
        assert_eq!(store.pending_count_at(now), 0);

        // Second take fails with NotFound (single-use).
        assert_eq!(
            store
                .take_by_id_at(&id, Some(&code), Some("fp-expected"), now)
                .err(),
            Some(PairResolveError::NotFound)
        );
        drop(created.decision_rx);
    }

    #[test]
    fn public_view_masks_pair_code_to_last_two_chars() {
        assert_eq!(pair_code_hint("ABCD-EFGH"), "****GH");
        assert_eq!(pair_code_hint("A"), "****A");
        assert_eq!(pair_code_hint(""), "****");

        let store = PairingStore::new();
        let created = store
            .create_at(params("10.0.0.1", "pk-1", "fp-1"), 600, 1_000)
            .unwrap();
        let full = created.view.pair_code.clone();
        let public = created.view.public();
        assert!(public.pair_code_hint.starts_with("****"));
        assert!(full.ends_with(&public.pair_code_hint[4..]));
        let json = serde_json::to_string(&public).unwrap();
        assert!(
            !json.contains(&full),
            "public view leaked pair_code: {json}"
        );
        assert!(!json.contains("\"pair_code\""), "{json}");
        assert!(json.contains("\"pair_code_hint\""), "{json}");
        // The internal/Telegram view still carries the full code.
        assert_eq!(store.list_at(1_000)[0].pair_code, full);
    }

    #[test]
    fn disconnected_worker_returns_worker_disconnected() {
        let store = PairingStore::new();
        let now = 1_000;
        let created = store
            .create_at(params("10.0.0.1", "pk-1", "fp-1"), 600, now)
            .unwrap();
        let id = created.view.id.clone();
        drop(created.decision_rx);

        assert_eq!(
            store.take_by_id_at(&id, None, None, now).err(),
            Some(PairResolveError::WorkerDisconnected)
        );
        assert_eq!(store.pending_count_at(now), 0);
    }
}
