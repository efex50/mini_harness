//! Persistent "known workers" inventory (F6) plus admin-managed tag overrides and notes (F10).
//!
//! Stored as `workers.json` next to the token store (memory-only when there is no token store).
//! Online/offline status is *not* persisted: it is derived at listing time from the live registry.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::fleet::health::WorkerHealth;
use crate::fleet::proto::WorkerInfo;
use crate::fleet::store_util;
use harness_core::inventory_detail::DetailedInventory;

const INVENTORY_FORMAT: u32 = 1;
/// Minimum interval between throttled (periodic) disk flushes.
const PERIODIC_SAVE_INTERVAL: Duration = Duration::from_secs(60);
pub const MAX_NOTES_LEN: usize = 2000;
pub const MAX_TAGS: usize = 32;
pub const MAX_TAG_LEN: usize = 64;
/// G10: maximum number of workers waiting in the pending-approval queue.
pub const MAX_PENDING_WORKERS: usize = 200;
/// G10: maximum number of total worker records kept in the inventory.
pub const MAX_INVENTORY_RECORDS: usize = 1000;
/// G10: maximum serialized size of `workers.json` (writes beyond this are refused).
pub const MAX_INVENTORY_BYTES: usize = 4 * 1024 * 1024;
/// G10: maximum length of a worker-reported hostname (longer hellos are clamped).
pub const MAX_HOSTNAME_LEN: usize = 128;

/// Clamps worker-reported metadata (`hostname`, `os`, `arch`, `version`) to
/// [`MAX_HOSTNAME_LEN`] characters so a hostile hello cannot bloat `workers.json` (G10).
fn clamp_field(s: &str) -> String {
    s.chars().take(MAX_HOSTNAME_LEN).collect()
}

/// Clamps worker-reported hello tags to the same limits admin tags obey (G10).
fn clamp_hello_tags(tags: &[String]) -> Vec<String> {
    tags.iter()
        .take(MAX_TAGS)
        .map(|t| t.chars().take(MAX_TAG_LEN).collect::<String>())
        .collect()
}

fn default_true() -> bool {
    true
}

/// Cryptographic identity status for an activated worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityStatus {
    #[default]
    Active,
    Frozen,
    Revoked,
}

/// Persisted record of one worker id that has ever connected.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerRecord {
    pub id: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub version: String,
    /// Tags from the worker's last hello (before admin overrides).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Admin-added tags.
    #[serde(default)]
    pub extra_tags: Vec<String>,
    /// Hello tags hidden by an admin.
    #[serde(default)]
    pub removed_tags: Vec<String>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub last_peer: String,
    #[serde(default)]
    pub first_seen: u64,
    #[serde(default)]
    pub last_seen: u64,
    #[serde(default)]
    pub total_connected_secs: u64,
    #[serde(default)]
    pub last_disconnect_reason: Option<String>,
    /// Whether this worker is approved to join the fleet (defaults to `true` for back-compat).
    #[serde(default = "default_true")]
    pub approved: bool,
    /// Unix seconds when this worker first entered the pending approval queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_since: Option<u64>,
    /// Base64-encoded 32-byte raw Ed25519 public key bound to this worker identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_pubkey: Option<String>,
    /// Current status of the worker's cryptographic identity.
    #[serde(default)]
    pub identity_status: IdentityStatus,
    /// Token id that originally activated (or most recently reactivated) this worker identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_by_token_id: Option<String>,
    /// Token name that originally activated (or most recently reactivated) this worker identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_by_token_name: Option<String>,
    /// Optional allowlist of worker-declared hello tags (`None` = unrestricted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_tags: Option<Vec<String>>,
    /// Unix seconds of the last accounting tick while connected (`None` while offline).
    #[serde(skip)]
    last_tick: Option<u64>,
}

impl WorkerRecord {
    /// Effective tags: `((hello tags filtered by approved_tags) - removed) U extra`, sorted and de-duplicated.
    pub fn effective_tags(&self) -> Vec<String> {
        match self.approved_tags {
            Some(ref allowed) => {
                let filtered: Vec<String> = self
                    .tags
                    .iter()
                    .filter(|t| allowed.contains(t))
                    .cloned()
                    .collect();
                effective_tags(&filtered, &self.extra_tags, &self.removed_tags)
            }
            None => effective_tags(&self.tags, &self.extra_tags, &self.removed_tags),
        }
    }
}

/// `(hello - removed) U extra`, sorted and de-duplicated.
pub fn effective_tags(hello: &[String], extra: &[String], removed: &[String]) -> Vec<String> {
    let mut set: BTreeSet<String> = hello
        .iter()
        .filter(|t| !removed.contains(t))
        .cloned()
        .collect();
    set.extend(extra.iter().cloned());
    set.into_iter().collect()
}

/// Validates and normalizes an admin-supplied tag list.
pub fn normalize_tags(raw: &[String]) -> anyhow::Result<Vec<String>> {
    let mut set = BTreeSet::new();
    for t in raw {
        let t = t.trim();
        if t.is_empty() || t.len() > MAX_TAG_LEN {
            bail!("tag must be 1..={MAX_TAG_LEN} characters");
        }
        if !t
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/'))
        {
            bail!("tag `{t}` may only contain [A-Za-z0-9._:/-]");
        }
        set.insert(t.to_string());
    }
    if set.len() > MAX_TAGS {
        bail!("at most {MAX_TAGS} tags are allowed");
    }
    Ok(set.into_iter().collect())
}

#[derive(Debug, Serialize, Deserialize)]
struct InventoryFile {
    version: u32,
    workers: Vec<WorkerRecord>,
}

struct Inner {
    records: HashMap<String, WorkerRecord>,
    dirty: bool,
    last_saved: Instant,
}

/// Thread-safe inventory of known workers with optional JSON persistence.
pub struct WorkerInventory {
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
}

/// Default inventory path next to the token store: `<dir of tokens.json>/workers.json`.
pub fn default_inventory_path_for(token_store: &Path) -> PathBuf {
    token_store
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("workers.json"))
        .unwrap_or_else(|| PathBuf::from("workers.json"))
}

impl WorkerInventory {
    /// In-memory inventory (nothing is written to disk).
    pub fn memory() -> Self {
        Self::build(None, HashMap::new())
    }

    /// Opens (or creates lazily) the inventory at `path`, loading any existing records.
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let path = path.into();
        let mut records = HashMap::new();
        match std::fs::read(&path) {
            Ok(bytes) if !bytes.iter().all(u8::is_ascii_whitespace) => {
                let file: InventoryFile = serde_json::from_slice(&bytes)
                    .with_context(|| format!("failed to parse worker inventory {path:?}"))?;
                for rec in file.workers {
                    records.insert(rec.id.clone(), rec);
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("failed to read worker inventory {path:?}"));
            }
        }
        Ok(Self::build(Some(path), records))
    }

    fn build(path: Option<PathBuf>, records: HashMap<String, WorkerRecord>) -> Self {
        Self {
            path,
            inner: Mutex::new(Inner {
                records,
                dirty: false,
                last_saved: Instant::now(),
            }),
        }
    }

    pub fn is_persistent(&self) -> bool {
        self.path.is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("inventory lock poisoned")
    }

    fn flush(&self, inner: &mut Inner) {
        inner.dirty = true;
        let Some(path) = self.path.as_ref() else {
            return;
        };
        let mut workers: Vec<WorkerRecord> = inner.records.values().cloned().collect();
        workers.sort_by(|a, b| a.id.cmp(&b.id));
        let file = InventoryFile {
            version: INVENTORY_FORMAT,
            workers,
        };
        let res = serde_json::to_vec_pretty(&file)
            .map_err(anyhow::Error::from)
            // G10: refuse to write an oversized workers.json (keeps the old file intact).
            .and_then(|bytes| {
                if bytes.len() > MAX_INVENTORY_BYTES {
                    Err(anyhow::anyhow!(
                        "serialized inventory is {} bytes (limit {MAX_INVENTORY_BYTES}); \
                         forgetting workers or lowering the pending queue is required",
                        bytes.len()
                    ))
                } else {
                    write_atomic(path, &bytes)
                }
            });
        match res {
            Ok(()) => {
                inner.dirty = false;
                inner.last_saved = Instant::now();
            }
            Err(err) => eprintln!("[fleet] failed to persist worker inventory: {err:#}"),
        }
    }

    /// Current number of records waiting for admin approval.
    fn pending_count(inner: &Inner) -> usize {
        inner.records.values().filter(|r| !r.approved).count()
    }

    /// G10: enforces the record / pending-queue caps for a *new* worker id.
    fn check_capacity(
        &self,
        inner: &Inner,
        is_new: bool,
        will_be_pending: bool,
    ) -> anyhow::Result<()> {
        if !is_new {
            return Ok(());
        }
        if inner.records.len() >= MAX_INVENTORY_RECORDS {
            bail!(
                "worker inventory is full ({MAX_INVENTORY_RECORDS} records); forget old workers first"
            );
        }
        if will_be_pending && Self::pending_count(inner) >= MAX_PENDING_WORKERS {
            bail!(
                "pending approval queue is full ({MAX_PENDING_WORKERS} workers); approve or reject pending workers first"
            );
        }
        Ok(())
    }

    /// Pre-checks that a brand-new activation (and, when it will need approval, a pending
    /// queue slot) would fit. Used before redeeming a single-use activation token so a
    /// `capacity` refusal does not burn the token (neon review; the authoritative check
    /// still runs inside `register_activated_worker` under the inventory lock).
    pub fn ensure_activation_capacity(&self, will_be_pending: bool) -> anyhow::Result<()> {
        let inner = self.lock();
        self.check_capacity(&inner, true, will_be_pending)
    }

    /// Records a (re)connection and returns the effective tags for the live worker.
    ///
    /// Fails (G10) when a brand-new worker id would exceed the inventory capacity.
    pub fn record_connect(&self, info: &WorkerInfo, now: u64) -> anyhow::Result<Vec<String>> {
        let mut inner = self.lock();
        let is_new = !inner.records.contains_key(&info.id);
        self.check_capacity(&inner, is_new, false)?;
        let rec = inner
            .records
            .entry(info.id.clone())
            .or_insert_with(|| WorkerRecord {
                id: info.id.clone(),
                hostname: String::new(),
                os: String::new(),
                arch: String::new(),
                version: String::new(),
                tags: Vec::new(),
                extra_tags: Vec::new(),
                removed_tags: Vec::new(),
                notes: String::new(),
                last_peer: String::new(),
                first_seen: now,
                last_seen: now,
                total_connected_secs: 0,
                last_disconnect_reason: None,
                approved: true,
                pending_since: None,
                identity_pubkey: None,
                identity_status: IdentityStatus::Active,
                activated_by_token_id: None,
                activated_by_token_name: None,
                approved_tags: None,
                last_tick: None,
            });
        // A replaced connection may not have been closed out yet: account what we know.
        if let Some(prev) = rec.last_tick.take() {
            rec.total_connected_secs += now.saturating_sub(prev);
        }
        rec.hostname = clamp_field(&info.hostname);
        rec.os = clamp_field(&info.os);
        rec.arch = clamp_field(&info.arch);
        rec.version = clamp_field(&info.version);
        rec.tags = clamp_hello_tags(&info.tags);
        rec.last_peer = info.peer.clone();
        rec.last_seen = now;
        rec.approved = true;
        rec.pending_since = None;
        rec.last_tick = Some(now);
        let eff = rec.effective_tags();
        self.flush(&mut inner);
        Ok(eff)
    }

    /// Records or refreshes a pending-approval worker without marking it connected.
    ///
    /// If an admin concurrently approved the worker before this call took the lock, the
    /// existing `approved = true` state is preserved. Fails (G10) when a brand-new pending
    /// worker would exceed the pending-queue or inventory capacity.
    pub fn record_pending(&self, info: &WorkerInfo, now: u64) -> anyhow::Result<WorkerRecord> {
        let mut inner = self.lock();
        let is_new = !inner.records.contains_key(&info.id);
        let will_be_pending = is_new || inner.records.get(&info.id).is_some_and(|r| !r.approved);
        self.check_capacity(&inner, is_new, will_be_pending)?;
        let rec = inner
            .records
            .entry(info.id.clone())
            .or_insert_with(|| WorkerRecord {
                id: info.id.clone(),
                hostname: String::new(),
                os: String::new(),
                arch: String::new(),
                version: String::new(),
                tags: Vec::new(),
                extra_tags: Vec::new(),
                removed_tags: Vec::new(),
                notes: String::new(),
                last_peer: String::new(),
                first_seen: now,
                last_seen: now,
                total_connected_secs: 0,
                last_disconnect_reason: None,
                approved: false,
                pending_since: Some(now),
                identity_pubkey: None,
                identity_status: IdentityStatus::Active,
                activated_by_token_id: None,
                activated_by_token_name: None,
                approved_tags: None,
                last_tick: None,
            });
        rec.hostname = clamp_field(&info.hostname);
        rec.os = clamp_field(&info.os);
        rec.arch = clamp_field(&info.arch);
        rec.version = clamp_field(&info.version);
        rec.tags = clamp_hello_tags(&info.tags);
        rec.last_peer = info.peer.clone();
        rec.last_seen = now;
        if !rec.approved {
            rec.pending_since.get_or_insert(now);
        }
        let out = rec.clone();
        self.flush(&mut inner);
        Ok(out)
    }

    /// Returns `true` if `id` is present in the inventory and approved.
    pub fn is_approved(&self, id: &str) -> bool {
        self.lock().records.get(id).is_some_and(|r| r.approved)
    }

    /// Returns `true` if `id` is present in the inventory and has a bound Ed25519 identity.
    pub fn has_identity(&self, id: &str) -> bool {
        self.lock()
            .records
            .get(id)
            .is_some_and(|r| r.identity_pubkey.is_some())
    }

    /// Returns `true` if `id` has a bound Ed25519 identity whose status is `Active`.
    pub fn is_identity_active(&self, id: &str) -> bool {
        self.lock().records.get(id).is_some_and(|r| {
            r.identity_pubkey.is_some() && r.identity_status == IdentityStatus::Active
        })
    }

    /// Registers a newly activated worker with an allocated unique worker ID and bound Ed25519 key.
    #[allow(clippy::too_many_arguments)]
    pub fn register_activated_worker(
        &self,
        requested_name: Option<&str>,
        hostname: &str,
        os: &str,
        arch: &str,
        version: &str,
        peer: &str,
        pubkey_b64: &str,
        token_id: &str,
        token_name: &str,
        approved_tags: Vec<String>,
        hello_tags: Vec<String>,
        approved: bool,
        now: u64,
    ) -> anyhow::Result<WorkerRecord> {
        crate::fleet::identity::validate_pubkey_b64(pubkey_b64)?;
        let normalized_approved = normalize_tags(&approved_tags)?;

        let mut inner = self.lock();
        // G10: a brand-new activation must fit the inventory (and pending queue) caps.
        self.check_capacity(&inner, true, !approved)?;
        let mut worker_id = None;
        for _ in 0..16 {
            let candidate =
                crate::fleet::identity::build_registered_worker_id(requested_name, hostname)?;
            if !inner.records.contains_key(&candidate) {
                worker_id = Some(candidate);
                break;
            }
        }
        let id = worker_id.ok_or_else(|| anyhow::anyhow!("failed to allocate unique worker id"))?;

        let rec = WorkerRecord {
            id: id.clone(),
            hostname: clamp_field(hostname),
            os: clamp_field(os),
            arch: clamp_field(arch),
            version: clamp_field(version),
            tags: clamp_hello_tags(&hello_tags),
            extra_tags: Vec::new(),
            removed_tags: Vec::new(),
            notes: String::new(),
            last_peer: peer.to_string(),
            first_seen: now,
            last_seen: now,
            total_connected_secs: 0,
            last_disconnect_reason: None,
            approved,
            pending_since: (!approved).then_some(now),
            identity_pubkey: Some(pubkey_b64.to_string()),
            identity_status: IdentityStatus::Active,
            activated_by_token_id: Some(token_id.to_string()),
            activated_by_token_name: Some(token_name.to_string()),
            approved_tags: Some(normalized_approved),
            last_tick: None,
        };
        inner.records.insert(id, rec.clone());
        self.flush(&mut inner);
        Ok(rec)
    }

    /// Re-binds an existing worker record to a new Ed25519 public key via a reactivation token.
    ///
    /// Preserves `extra_tags`, `removed_tags`, `approved_tags`, `notes`, `approved`,
    /// `first_seen`, and `total_connected_secs`.
    pub fn reactivate_worker_identity(
        &self,
        worker_id: &str,
        new_pubkey_b64: &str,
        token_id: &str,
        token_name: &str,
        now: u64,
    ) -> anyhow::Result<Option<WorkerRecord>> {
        crate::fleet::identity::validate_pubkey_b64(new_pubkey_b64)?;
        let mut inner = self.lock();
        let Some(rec) = inner.records.get_mut(worker_id) else {
            return Ok(None);
        };
        rec.identity_pubkey = Some(new_pubkey_b64.to_string());
        rec.identity_status = IdentityStatus::Active;
        rec.activated_by_token_id = Some(token_id.to_string());
        rec.activated_by_token_name = Some(token_name.to_string());
        rec.last_seen = now;
        let out = rec.clone();
        self.flush(&mut inner);
        Ok(Some(out))
    }

    /// Rotates a worker's active Ed25519 public key after verifying possession of `expected_old_pubkey`.
    pub fn rotate_worker_pubkey(
        &self,
        worker_id: &str,
        expected_old_pubkey: &str,
        new_pubkey_b64: &str,
    ) -> anyhow::Result<WorkerRecord> {
        crate::fleet::identity::validate_pubkey_b64(new_pubkey_b64)?;
        let mut inner = self.lock();
        let Some(rec) = inner.records.get_mut(worker_id) else {
            bail!("unknown worker `{worker_id}`");
        };
        if rec.identity_status != IdentityStatus::Active {
            bail!("worker `{worker_id}` identity is not active");
        }
        let Some(ref current_pub) = rec.identity_pubkey else {
            bail!("worker `{worker_id}` has no cryptographic identity");
        };
        if !crate::fleet::proto::constant_time_eq(
            current_pub.as_bytes(),
            expected_old_pubkey.as_bytes(),
        ) {
            bail!("worker `{worker_id}` public key mismatch during rotation");
        }
        rec.identity_pubkey = Some(new_pubkey_b64.to_string());
        let out = rec.clone();
        self.flush(&mut inner);
        Ok(out)
    }

    /// Updates a worker's cryptographic identity status (`Revoked` is terminal until reactivated).
    pub fn set_identity_status(
        &self,
        worker_id: &str,
        new_status: IdentityStatus,
    ) -> anyhow::Result<Option<WorkerRecord>> {
        let mut inner = self.lock();
        let Some(rec) = inner.records.get_mut(worker_id) else {
            return Ok(None);
        };
        if rec.identity_pubkey.is_none() {
            bail!("worker `{worker_id}` has no cryptographic identity");
        }
        if rec.identity_status == IdentityStatus::Revoked && new_status != IdentityStatus::Revoked {
            bail!(
                "worker `{worker_id}` identity is revoked (terminal; issue a reactivation token)"
            );
        }
        rec.identity_status = new_status;
        let out = rec.clone();
        self.flush(&mut inner);
        Ok(Some(out))
    }

    /// Sets or clears the allowlist of worker-declared hello tags for `worker_id`.
    pub fn set_approved_tags(
        &self,
        worker_id: &str,
        approved_tags: Option<&[String]>,
    ) -> anyhow::Result<Option<WorkerRecord>> {
        let normalized = approved_tags.map(normalize_tags).transpose()?;
        let mut inner = self.lock();
        let Some(rec) = inner.records.get_mut(worker_id) else {
            return Ok(None);
        };
        rec.approved_tags = normalized;
        let out = rec.clone();
        self.flush(&mut inner);
        Ok(Some(out))
    }

    /// Approves a worker record, clearing `pending_since`. Returns `None` if unknown.
    pub fn approve(&self, id: &str) -> Option<WorkerRecord> {
        self.approve_pending(id).map(|(rec, _)| rec)
    }

    /// Approves a worker record, returning `(record, was_pending)`.
    ///
    /// When the worker was already approved, `was_pending` is `false` and the file is not rewritten,
    /// allowing concurrent Admin API and Telegram approvals to detect already-resolved enrollments.
    pub fn approve_pending(&self, id: &str) -> Option<(WorkerRecord, bool)> {
        let mut inner = self.lock();
        let rec = inner.records.get_mut(id)?;
        let was_pending = !rec.approved;
        if was_pending {
            rec.approved = true;
            rec.pending_since = None;
            let out = rec.clone();
            self.flush(&mut inner);
            Some((out, true))
        } else {
            Some((rec.clone(), false))
        }
    }

    /// Periodic accounting while a worker is online (disk flush is throttled).
    pub fn touch(&self, id: &str, now: u64) {
        let mut inner = self.lock();
        let Some(rec) = inner.records.get_mut(id) else {
            return;
        };
        if let Some(prev) = rec.last_tick {
            rec.total_connected_secs += now.saturating_sub(prev);
            rec.last_tick = Some(now);
        }
        rec.last_seen = now;
        inner.dirty = true;
        if inner.last_saved.elapsed() >= PERIODIC_SAVE_INTERVAL {
            self.flush(&mut inner);
        }
    }

    /// Records a disconnect with a human-readable reason.
    pub fn record_disconnect(&self, id: &str, reason: &str, now: u64) {
        let mut inner = self.lock();
        let Some(rec) = inner.records.get_mut(id) else {
            return;
        };
        if let Some(prev) = rec.last_tick.take() {
            rec.total_connected_secs += now.saturating_sub(prev);
        }
        rec.last_seen = now;
        rec.last_disconnect_reason = Some(reason.to_string());
        self.flush(&mut inner);
    }

    pub fn get(&self, id: &str) -> Option<WorkerRecord> {
        self.lock().records.get(id).cloned()
    }

    pub fn list(&self) -> Vec<WorkerRecord> {
        let mut v: Vec<WorkerRecord> = self.lock().records.values().cloned().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    pub fn len(&self) -> usize {
        self.lock().records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Updates admin-managed overrides. `None` leaves a field unchanged. Returns the new record.
    pub fn patch(
        &self,
        id: &str,
        extra_tags: Option<&[String]>,
        removed_tags: Option<&[String]>,
        notes: Option<&str>,
    ) -> anyhow::Result<Option<WorkerRecord>> {
        let extra = extra_tags.map(normalize_tags).transpose()?;
        let removed = removed_tags.map(normalize_tags).transpose()?;
        if let Some(n) = notes
            && n.chars().count() > MAX_NOTES_LEN
        {
            bail!("notes are limited to {MAX_NOTES_LEN} characters");
        }
        let mut inner = self.lock();
        let Some(rec) = inner.records.get_mut(id) else {
            return Ok(None);
        };
        if let Some(e) = extra {
            rec.extra_tags = e;
        }
        if let Some(r) = removed {
            rec.removed_tags = r;
        }
        if let Some(n) = notes {
            rec.notes = n.to_string();
        }
        let out = rec.clone();
        self.flush(&mut inner);
        Ok(Some(out))
    }

    /// Forgets a worker. Returns `true` if a record was removed.
    pub fn forget(&self, id: &str) -> bool {
        let mut inner = self.lock();
        let removed = inner.records.remove(id).is_some();
        if removed {
            self.flush(&mut inner);
        }
        removed
    }

    /// Total seconds connected including the currently running session.
    pub fn live_total_secs(rec: &WorkerRecord, now: u64) -> u64 {
        rec.total_connected_secs
            + rec
                .last_tick
                .map(|t| now.saturating_sub(t))
                .unwrap_or_default()
    }

    /// Forces a flush of pending periodic updates.
    pub fn save(&self) {
        let mut inner = self.lock();
        if inner.dirty {
            self.flush(&mut inner);
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)
                .with_context(|| format!("failed to create inventory directory {p:?}"))?;
            p
        }
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("workers.json");
    let tmp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// Merged online/offline view of one known worker, as served by `GET /api/workers`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerInventoryView {
    pub id: String,
    /// `online` | `busy` | `degraded` | `offline`.
    pub status: String,
    pub online: bool,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub version_mismatch: bool,
    /// Effective tags (what selectors and token scopes see).
    pub tags: Vec<String>,
    pub hello_tags: Vec<String>,
    pub extra_tags: Vec<String>,
    pub removed_tags: Vec<String>,
    pub notes: String,
    pub last_peer: String,
    pub first_seen: u64,
    pub last_seen: u64,
    /// Seconds since the worker disconnected (`None` while online).
    pub offline_secs: Option<u64>,
    pub total_connected_secs: u64,
    pub last_disconnect_reason: Option<String>,
    pub connected_secs: Option<u64>,
    pub rtt_ms: Option<u64>,
    pub active_tasks: usize,
    pub inflight: usize,
    pub draining: bool,
    /// Worker advertises (and has opted in to) remote lifecycle control.
    pub control: bool,
    pub prompt: bool,
    #[serde(default)]
    pub shell_pty: bool,
    #[serde(default)]
    pub introspect: bool,
    #[serde(default)]
    pub shell_reattach: bool,
    #[serde(default)]
    pub remote_approval: bool,
    #[serde(default)]
    pub sessions: bool,
    #[serde(default)]
    pub files: bool,
    #[serde(default)]
    pub upload: bool,
    pub permission: Option<String>,
    pub cwd: Option<String>,
    pub token_name: Option<String>,
    #[serde(default = "default_true")]
    pub approved: bool,
    #[serde(default)]
    pub pending_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<WorkerHealth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_age_secs: Option<u64>,
    /// Recent samples, oldest first (F9).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health_history: Vec<crate::fleet::registry::HealthSample>,
    #[serde(default)]
    pub has_identity: bool,
    #[serde(default)]
    pub identity_status: IdentityStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_by_token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_by_token_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_tags: Option<Vec<String>>,
}

// ---------------------------------------------------------------- R7 detailed inventory

/// Latest [`DetailedInventory`] per worker, persisted next to the token store.
pub struct DetailedInventoryStore {
    path: Option<PathBuf>,
    docs: Mutex<std::collections::BTreeMap<String, DetailedInventory>>,
}

impl DetailedInventoryStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let docs = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            docs: Mutex::new(docs),
        })
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<String, DetailedInventory>> {
        self.docs.lock().expect("detail inventory lock poisoned")
    }

    pub fn get(&self, worker_id: &str) -> Option<DetailedInventory> {
        self.lock().get(worker_id).cloned()
    }

    pub fn all(&self) -> std::collections::BTreeMap<String, DetailedInventory> {
        self.lock().clone()
    }

    /// Applies a `worker/inventory_collect` reply. Returns `true` when the content changed.
    pub fn apply_reply(&self, worker_id: &str, reply: &serde_json::Value) -> anyhow::Result<bool> {
        let mut docs = self.lock();
        if reply.get("unchanged").and_then(serde_json::Value::as_bool) == Some(true) {
            let at = reply
                .get("collected_at_unix")
                .and_then(serde_json::Value::as_u64);
            if let (Some(doc), Some(at)) = (docs.get_mut(worker_id), at) {
                doc.collected_at_unix = at;
            }
            return Ok(false);
        }
        let mut doc: DetailedInventory = serde_json::from_value(
            reply
                .get("inventory")
                .cloned()
                .context("reply has no inventory")?,
        )?;
        // Worker data is untrusted: bound it and recompute the hash.
        doc.sanitize();
        let changed = docs
            .get(worker_id)
            .is_none_or(|old| old.sha256 != doc.sha256);
        docs.insert(worker_id.to_string(), doc);
        store_util::save_logged(self.path.as_deref(), &*docs);
        Ok(changed)
    }

    pub fn forget(&self, worker_id: &str) {
        let mut docs = self.lock();
        if docs.remove(worker_id).is_some() {
            store_util::save_logged(self.path.as_deref(), &*docs);
        }
    }
}

/// RFC 4180 quoting plus formula-injection neutralization for spreadsheet apps.
pub fn csv_cell(raw: &str) -> String {
    let mut cell = raw.to_string();
    if cell.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        cell.insert(0, '\'');
    }
    if cell.contains([',', '"', '\n', '\r']) {
        cell = format!("\"{}\"", cell.replace('"', "\"\""));
    }
    cell
}

fn csv_line(out: &mut String, cells: &[&str]) {
    let line: Vec<String> = cells.iter().map(|c| csv_cell(c)).collect();
    out.push_str(&line.join(","));
    out.push_str("\r\n");
}

/// One row per worker, or one row per installed package with `software == true`.
pub fn inventory_csv(rows: &[(String, DetailedInventory)], software: bool) -> String {
    let mut out = String::new();
    if software {
        csv_line(&mut out, &["worker_id", "name", "version", "source"]);
        for (id, inv) in rows {
            for p in &inv.software {
                csv_line(&mut out, &[id, &p.name, &p.version, &p.source]);
            }
        }
        return out;
    }
    csv_line(
        &mut out,
        &[
            "worker_id",
            "os",
            "os_version",
            "kernel",
            "cpu",
            "cores",
            "ram_bytes",
            "model",
            "serial",
            "disks",
            "nics",
            "software_count",
            "logged_in",
            "admins",
            "collected_at_unix",
        ],
    );
    for (id, inv) in rows {
        let disks: Vec<String> = inv
            .hw
            .disks
            .iter()
            .map(|d| format!("{}:{}", d.name, d.size_bytes))
            .collect();
        let nics: Vec<String> = inv
            .hw
            .nics
            .iter()
            .map(|n| format!("{}={}", n.name, n.mac))
            .collect();
        csv_line(
            &mut out,
            &[
                id,
                &inv.os.name,
                &inv.os.version,
                &inv.os.kernel,
                &inv.hw.cpu,
                &inv.hw.cores.to_string(),
                &inv.hw.ram_bytes.to_string(),
                &inv.hw.model,
                &inv.hw.serial,
                &disks.join(";"),
                &nics.join(";"),
                &inv.software.len().to_string(),
                &inv.users.logged_in.join(";"),
                &inv.users.admins.join(";"),
                &inv.collected_at_unix.to_string(),
            ],
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_neutralizes_formulas_and_quotes() {
        for bad in ["=1+1", "+x", "-x", "@SUM(A1)"] {
            assert!(csv_cell(bad).starts_with('\''), "{bad}");
        }
        assert_eq!(csv_cell("plain"), "plain");
        assert_eq!(csv_cell("a,\"b\""), "\"a,\"\"b\"\"\"");
        assert_eq!(csv_cell("=a,b"), "\"'=a,b\"");
        let mut inv = DetailedInventory::default();
        inv.software
            .push(harness_core::inventory_detail::SoftwareItem {
                name: "=HYPERLINK(\"x\")".into(),
                version: "1".into(),
                source: "dpkg".into(),
            });
        let rows = vec![("w1".to_string(), inv)];
        assert!(inventory_csv(&rows, true).contains("\"'=HYPERLINK"));
        assert_eq!(inventory_csv(&rows, false).lines().count(), 2);
    }

    #[test]
    fn detail_store_applies_replies_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inv.json");
        let store = DetailedInventoryStore::open(Some(path.clone())).unwrap();
        let mut doc = DetailedInventory::default();
        doc.os.name = "Linux".into();
        let reply = serde_json::json!({ "unchanged": false, "inventory": doc });
        assert!(store.apply_reply("w", &reply).unwrap());
        assert!(!store.apply_reply("w", &reply).unwrap());
        let unchanged = serde_json::json!({ "unchanged": true, "collected_at_unix": 42 });
        assert!(!store.apply_reply("w", &unchanged).unwrap());
        assert_eq!(store.get("w").unwrap().collected_at_unix, 42);
        assert!(store.apply_reply("w", &serde_json::json!({})).is_err());
        let reopened = DetailedInventoryStore::open(Some(path)).unwrap();
        assert_eq!(reopened.get("w").unwrap().os.name, "Linux");
    }
    use crate::fleet::proto::WorkerCaps;

    fn info(id: &str, tags: &[&str]) -> WorkerInfo {
        WorkerInfo {
            id: id.to_string(),
            nonce: "n".to_string(),
            version: "1.2.3".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            hostname: "host".to_string(),
            cwd: "/w".to_string(),
            tags: tags.iter().map(ToString::to_string).collect(),
            permission: "auto-read".to_string(),
            allow_outside_workspace: false,
            caps: WorkerCaps::default(),
            peer: "10.0.0.1:5555".to_string(),
        }
    }

    #[test]
    fn effective_tag_math() {
        let s = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            effective_tags(&s(&["a", "b"]), &s(&["c", "a"]), &s(&["b"])),
            s(&["a", "c"])
        );
        assert!(normalize_tags(&s(&["bad tag"])).is_err());
        assert!(normalize_tags(&s(&[""])).is_err());
        assert_eq!(normalize_tags(&s(&[" x ", "x"])).unwrap(), s(&["x"]));
    }

    #[test]
    fn persistence_round_trip_and_offline_accounting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("workers.json");
        {
            let inv = WorkerInventory::open(&path).unwrap();
            assert!(inv.is_empty());
            let eff = inv
                .record_connect(&info("w1", &["gpu", "linux"]), 1000)
                .unwrap();
            assert_eq!(eff, vec!["gpu".to_string(), "linux".to_string()]);
            inv.touch("w1", 1030);
            inv.patch(
                "w1",
                Some(&["prod".to_string()]),
                Some(&["gpu".to_string()]),
                Some("rack 4"),
            )
            .unwrap()
            .unwrap();
            inv.record_disconnect("w1", "heartbeat timeout", 1100);
        }
        let inv = WorkerInventory::open(&path).unwrap();
        let rec = inv.get("w1").expect("persisted");
        assert_eq!(rec.first_seen, 1000);
        assert_eq!(rec.last_seen, 1100);
        assert_eq!(rec.total_connected_secs, 100);
        assert_eq!(
            rec.last_disconnect_reason.as_deref(),
            Some("heartbeat timeout")
        );
        assert_eq!(rec.notes, "rack 4");
        assert_eq!(
            rec.effective_tags(),
            vec!["linux".to_string(), "prod".to_string()]
        );
        assert_eq!(WorkerInventory::live_total_secs(&rec, 9999), 100);

        // Reconnect keeps overrides, refreshes hello data, keeps first_seen.
        let eff = inv
            .record_connect(&info("w1", &["gpu", "arm"]), 2000)
            .unwrap();
        assert_eq!(eff, vec!["arm".to_string(), "prod".to_string()]);
        assert_eq!(inv.get("w1").unwrap().first_seen, 1000);
        assert!(inv.forget("w1"));
        assert!(!inv.forget("w1"));
        assert!(WorkerInventory::open(&path).unwrap().is_empty());
    }

    #[test]
    fn patch_unknown_and_invalid() {
        let inv = WorkerInventory::memory();
        assert!(inv.patch("nope", None, None, Some("x")).unwrap().is_none());
        inv.record_connect(&info("w", &[]), 1).unwrap();
        assert!(
            inv.patch("w", Some(&["a b".to_string()]), None, None)
                .is_err()
        );
        assert!(
            inv.patch("w", None, None, Some(&"x".repeat(MAX_NOTES_LEN + 1)))
                .is_err()
        );
    }

    #[test]
    fn pending_queue_and_inventory_capacity_limits_g10() {
        let inv = WorkerInventory::memory();
        // Fill the pending queue to the cap.
        for i in 0..MAX_PENDING_WORKERS {
            let rec = inv
                .record_pending(&info(&format!("w-pending-{i}"), &[]), 1000 + i as u64)
                .unwrap();
            assert!(!rec.approved);
        }
        // One more pending worker is refused with a clear error.
        let err = inv
            .record_pending(&info("w-overflow", &[]), 9999)
            .unwrap_err();
        assert!(err.to_string().contains("pending approval queue is full"));

        // Approving frees queue slots again.
        inv.approve("w-pending-0").unwrap();
        assert!(inv.record_pending(&info("w-overflow", &[]), 10_000).is_ok());

        // The total record cap is enforced for new ids too.
        let inv2 = WorkerInventory::memory();
        for i in 0..MAX_INVENTORY_RECORDS {
            inv2.record_connect(&info(&format!("w-{i}"), &[]), 1)
                .unwrap();
        }
        let err = inv2.record_connect(&info("w-extra", &[]), 2).unwrap_err();
        assert!(err.to_string().contains("inventory is full"));
        // Known ids keep connecting fine at the cap.
        assert!(inv2.record_connect(&info("w-0", &[]), 3).is_ok());
    }

    #[test]
    fn worker_reported_fields_are_clamped_g10() {
        let inv = WorkerInventory::memory();
        let mut hi = info("w-big", &[]);
        hi.hostname = "h".repeat(5000);
        hi.os = "o".repeat(5000);
        hi.tags = (0..100)
            .map(|i| format!("tag-{i}-{}", "x".repeat(100)))
            .collect();
        inv.record_connect(&hi, 1).unwrap();
        let rec = inv.get("w-big").unwrap();
        assert_eq!(rec.hostname.chars().count(), MAX_HOSTNAME_LEN);
        assert_eq!(rec.os.chars().count(), MAX_HOSTNAME_LEN);
        assert!(rec.tags.len() <= MAX_TAGS);
        assert!(rec.tags.iter().all(|t| t.chars().count() <= MAX_TAG_LEN));

        // Pending records are clamped too.
        let mut hp = info("w-big-pending", &[]);
        hp.hostname = "h".repeat(5000);
        let rec = inv.record_pending(&hp, 2).unwrap();
        assert_eq!(rec.hostname.chars().count(), MAX_HOSTNAME_LEN);
    }

    #[test]
    fn old_inventory_json_defaults_to_approved_and_pending_approve_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workers.json");
        let old_json = r#"{
            "version": 1,
            "workers": [
                {
                    "id": "legacy-w",
                    "hostname": "old-host",
                    "os": "linux",
                    "arch": "x86_64",
                    "version": "0.1.0",
                    "tags": ["gpu"],
                    "extra_tags": [],
                    "removed_tags": [],
                    "notes": "",
                    "last_peer": "10.0.0.2:1234",
                    "first_seen": 100,
                    "last_seen": 200,
                    "total_connected_secs": 50,
                    "last_disconnect_reason": null
                }
            ]
        }"#;
        std::fs::write(&path, old_json).unwrap();

        let inv = WorkerInventory::open(&path).unwrap();
        let legacy = inv.get("legacy-w").unwrap();
        assert!(legacy.approved);
        assert_eq!(legacy.pending_since, None);
        assert!(inv.is_approved("legacy-w"));

        // Unknown worker recorded as pending stays unapproved until approve().
        let p = inv.record_pending(&info("new-w", &["cpu"]), 500).unwrap();
        assert!(!p.approved);
        assert_eq!(p.pending_since, Some(500));
        assert!(!inv.is_approved("new-w"));

        // Refreshing preserves the original pending_since timestamp.
        let p2 = inv
            .record_pending(&info("new-w", &["cpu", "fast"]), 600)
            .unwrap();
        assert!(!p2.approved);
        assert_eq!(p2.pending_since, Some(500));
        assert_eq!(p2.last_seen, 600);

        let approved = inv.approve("new-w").unwrap();
        assert!(approved.approved);
        assert_eq!(approved.pending_since, None);
        assert!(inv.is_approved("new-w"));
        assert!(!inv.has_identity("legacy-w"));
        assert!(!inv.is_identity_active("legacy-w"));
    }

    #[test]
    fn activation_tag_restriction_rotation_status_and_reactivation() {
        use crate::fleet::identity::generate_ed25519_keypair;
        use crate::fleet::proto::b64_encode;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workers.json");
        let inv = WorkerInventory::open(&path).unwrap();

        let (_, pub1) = generate_ed25519_keypair().unwrap();
        let pub1_b64 = b64_encode(&pub1);
        let (_, pub2) = generate_ed25519_keypair().unwrap();
        let pub2_b64 = b64_encode(&pub2);
        let (_, pub3) = generate_ed25519_keypair().unwrap();
        let pub3_b64 = b64_encode(&pub3);

        // Register activated worker with restricted approved_tags ["gpu", "linux"].
        let rec = inv
            .register_activated_worker(
                Some("Build Box"),
                "host1",
                "linux",
                "x86_64",
                "1.0.0",
                "10.0.0.1:4000",
                &pub1_b64,
                "tk_11112222",
                "act-1",
                vec!["gpu".into(), "linux".into()],
                vec!["gpu".into(), "prod-secret".into()],
                true,
                1000,
            )
            .unwrap();
        assert!(rec.id.starts_with("build-box-host1-"));
        assert!(inv.has_identity(&rec.id));
        assert!(inv.is_identity_active(&rec.id));
        assert_eq!(rec.identity_pubkey.as_deref(), Some(pub1_b64.as_str()));
        assert_eq!(rec.identity_status, IdentityStatus::Active);
        assert_eq!(rec.activated_by_token_id.as_deref(), Some("tk_11112222"));
        assert_eq!(rec.activated_by_token_name.as_deref(), Some("act-1"));
        // Unapproved hello tag "prod-secret" is stripped from effective_tags().
        assert_eq!(rec.effective_tags(), vec!["gpu".to_string()]);

        // Admin extra_tags still apply alongside approved_tags, and reconnect preserves approved_tags.
        inv.patch(&rec.id, Some(&["admin-added".into()]), None, Some("notes"))
            .unwrap()
            .unwrap();
        let eff = inv
            .record_connect(&info(&rec.id, &["gpu", "linux", "rogue"]), 1010)
            .unwrap();
        assert_eq!(
            eff,
            vec![
                "admin-added".to_string(),
                "gpu".to_string(),
                "linux".to_string()
            ]
        );

        // Rotate key: wrong expected_old_pubkey fails; matching succeeds.
        assert!(
            inv.rotate_worker_pubkey(&rec.id, &pub2_b64, &pub3_b64)
                .is_err()
        );
        let rotated = inv
            .rotate_worker_pubkey(&rec.id, &pub1_b64, &pub2_b64)
            .unwrap();
        assert_eq!(rotated.identity_pubkey.as_deref(), Some(pub2_b64.as_str()));

        // Freeze -> unfreeze -> revoke (terminal for set_identity_status).
        let frozen = inv
            .set_identity_status(&rec.id, IdentityStatus::Frozen)
            .unwrap()
            .unwrap();
        assert_eq!(frozen.identity_status, IdentityStatus::Frozen);
        assert!(!inv.is_identity_active(&rec.id));
        assert!(
            inv.rotate_worker_pubkey(&rec.id, &pub2_b64, &pub3_b64)
                .is_err()
        );

        inv.set_identity_status(&rec.id, IdentityStatus::Active)
            .unwrap()
            .unwrap();
        assert!(inv.is_identity_active(&rec.id));

        inv.set_identity_status(&rec.id, IdentityStatus::Revoked)
            .unwrap()
            .unwrap();
        assert!(!inv.is_identity_active(&rec.id));
        assert!(
            inv.set_identity_status(&rec.id, IdentityStatus::Active)
                .is_err()
        );

        // Reactivate restores Active status with new key while preserving overrides and notes.
        let reactivated = inv
            .reactivate_worker_identity(&rec.id, &pub3_b64, "tk_33334444", "re-1", 2000)
            .unwrap()
            .unwrap();
        assert_eq!(
            reactivated.identity_pubkey.as_deref(),
            Some(pub3_b64.as_str())
        );
        assert_eq!(reactivated.identity_status, IdentityStatus::Active);
        assert_eq!(
            reactivated.activated_by_token_id.as_deref(),
            Some("tk_33334444")
        );
        assert_eq!(reactivated.notes, "notes");
        assert_eq!(reactivated.first_seen, 1000);
        assert_eq!(reactivated.extra_tags, vec!["admin-added".to_string()]);
        assert_eq!(
            reactivated.approved_tags,
            Some(vec!["gpu".to_string(), "linux".to_string()])
        );

        // set_approved_tags(None) removes tag restriction; empty list blocks all hello tags.
        let unrestricted = inv.set_approved_tags(&rec.id, None).unwrap().unwrap();
        assert_eq!(
            unrestricted.effective_tags(),
            vec![
                "admin-added".to_string(),
                "gpu".to_string(),
                "linux".to_string(),
                "rogue".to_string()
            ]
        );
        let empty_allowed = inv.set_approved_tags(&rec.id, Some(&[])).unwrap().unwrap();
        assert_eq!(
            empty_allowed.effective_tags(),
            vec!["admin-added".to_string()]
        );

        // Persisted across reload.
        let reloaded = WorkerInventory::open(&path).unwrap();
        let rec2 = reloaded.get(&rec.id).unwrap();
        assert_eq!(rec2.identity_pubkey.as_deref(), Some(pub3_b64.as_str()));
        assert_eq!(rec2.approved_tags, Some(Vec::new()));
    }
}
