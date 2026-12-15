//! Task-scoped temporary leases (G15) and the worker's hash-chained local audit log.
//!
//! Leases live only in memory: dropping the [`LeaseStore`] (disconnect, restart) revokes
//! everything. Deadlines are monotonic so a stepped wall clock cannot extend a lease.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};
use ring::signature::{ED25519, Ed25519KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fleet::proto::{b64_decode, b64_encode, digest_hex};
use crate::policy::{
    CAP_FILES_READ, CAP_FILES_WRITE, CAP_SHELL, CLOCK_SKEW_SECS, is_valid_capability, push_field,
};

const SIGN_DOMAIN: &[u8] = b"MHLEASEv1";
/// Domain of path-scoped leases; additionally binds [`TaskLease::scope`].
const SIGN_DOMAIN_V2: &[u8] = b"MHLEASEv2";
const MAX_SCOPE_LEN: usize = 4096;
const MAX_ACTIVE_LEASES: usize = 256;
const MAX_SEEN_LEASE_IDS: usize = 16 * 1024;
const MAX_ID_LEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskLease {
    pub lease_id: String,
    pub task_id: String,
    pub principal: String,
    pub worker_id: String,
    /// `files.read`, `files.write`, `shell` or `action:<name>`.
    pub capability: String,
    pub issued_at: u64,
    pub expires_at: u64,
    #[serde(default)]
    pub max_uses: Option<u32>,
    /// Absolute path on the worker this lease widens the task to (v2). A scoped lease is only
    /// a path grant: [`LeaseStore::authorize`] never accepts it as a plain capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Base64 Ed25519 signature by the server lease key.
    #[serde(default)]
    pub signature: String,
}

impl TaskLease {
    fn signed_bytes(&self) -> Vec<u8> {
        let mut out = match self.scope {
            Some(_) => SIGN_DOMAIN_V2,
            None => SIGN_DOMAIN,
        }
        .to_vec();
        for field in [
            &self.lease_id,
            &self.task_id,
            &self.principal,
            &self.worker_id,
            &self.capability,
        ] {
            push_field(&mut out, field.as_bytes());
        }
        push_field(&mut out, &self.issued_at.to_be_bytes());
        push_field(&mut out, &self.expires_at.to_be_bytes());
        let uses = self.max_uses.map(u32::to_be_bytes);
        push_field(&mut out, uses.as_ref().map_or(&[][..], |u| &u[..]));
        if let Some(scope) = &self.scope {
            push_field(&mut out, scope.as_bytes());
        }
        out
    }

    pub fn sign(&mut self, pkcs8: &[u8]) -> anyhow::Result<()> {
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8).map_err(|_| anyhow!("invalid Ed25519 key"))?;
        self.signature = b64_encode(pair.sign(&self.signed_bytes()).as_ref());
        Ok(())
    }

    pub fn verify(&self, pubkey_b64: &str) -> bool {
        let (Some(key), Some(sig)) = (b64_decode(pubkey_b64), b64_decode(&self.signature)) else {
            return false;
        };
        UnparsedPublicKey::new(&ED25519, key)
            .verify(&self.signed_bytes(), &sig)
            .is_ok()
    }
}

/// The triple a request presents to use a specific lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseRef {
    pub task_id: String,
    pub principal: String,
    pub lease_id: String,
}

#[derive(Debug, Clone)]
pub struct ActiveLease {
    pub lease: TaskLease,
    pub deadline: Instant,
    pub uses: u32,
}

impl ActiveLease {
    fn permits(&self, capability: &str, reference: Option<&LeaseRef>, now: Instant) -> bool {
        self.deadline > now
            && self.lease.capability == capability
            && self.lease.scope.is_none()
            && self.lease.max_uses.is_none_or(|max| self.uses < max)
            && reference.is_none_or(|r| {
                r.lease_id == self.lease.lease_id
                    && r.task_id == self.lease.task_id
                    && r.principal == self.lease.principal
            })
    }
}

/// Outcome of a successful [`LeaseStore::authorize`].
#[derive(Debug, Clone)]
pub struct LeaseUse {
    pub lease: TaskLease,
    pub deadline: Instant,
    /// This was the last permitted use; the lease is gone.
    pub exhausted: bool,
}

#[derive(Debug, Default)]
pub struct LeaseStore {
    by_task: HashMap<String, Vec<ActiveLease>>,
    /// Ids ever granted, so a revoked or exhausted lease cannot be replayed.
    seen: HashSet<String>,
}

impl LeaseStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates and stores a lease. The caller must already have checked the policy ceiling.
    /// `trusted_keys` empty means the authenticated server channel is the only authority,
    /// except for scoped (v2) leases, which always need a trusted signature.
    pub fn grant(
        &mut self,
        lease: TaskLease,
        worker_id: &str,
        max_ttl_secs: u64,
        trusted_keys: &[String],
        now_unix: u64,
        now: Instant,
    ) -> anyhow::Result<Instant> {
        for (name, value) in [
            ("lease_id", &lease.lease_id),
            ("task_id", &lease.task_id),
            ("principal", &lease.principal),
        ] {
            if value.is_empty() || value.len() > MAX_ID_LEN || value.chars().any(char::is_control) {
                bail!("invalid {name}");
            }
        }
        if !trusted_keys.is_empty() && !trusted_keys.iter().any(|k| lease.verify(k)) {
            bail!("lease signature is missing or not from a trusted lease key");
        }
        if let Some(scope) = &lease.scope {
            if trusted_keys.is_empty() {
                bail!("scoped leases require a trusted lease key");
            }
            let path = Path::new(scope);
            if !path.is_absolute()
                || scope.len() > MAX_SCOPE_LEN
                || scope.chars().any(char::is_control)
                || path.components().any(|c| c == Component::ParentDir)
            {
                bail!("invalid lease scope");
            }
            if !matches!(
                lease.capability.as_str(),
                CAP_FILES_READ | CAP_FILES_WRITE | CAP_SHELL
            ) {
                bail!(
                    "capability `{}` cannot carry a path scope",
                    lease.capability
                );
            }
        }
        if lease.worker_id != worker_id {
            bail!("lease is addressed to a different worker");
        }
        if !is_valid_capability(&lease.capability) {
            bail!("unknown capability `{}`", lease.capability);
        }
        if lease.max_uses == Some(0) {
            bail!("max_uses must be positive");
        }
        if lease.issued_at > now_unix.saturating_add(CLOCK_SKEW_SECS) {
            bail!("lease was issued in the future");
        }
        let ttl = lease
            .expires_at
            .saturating_sub(lease.issued_at)
            .min(lease.expires_at.saturating_sub(now_unix))
            .min(max_ttl_secs);
        if ttl == 0 {
            bail!("lease has already expired");
        }
        // `seen` is never pruned: it is bounded and dies with the connection.
        if self.by_task.values().map(Vec::len).sum::<usize>() >= MAX_ACTIVE_LEASES
            || self.seen.len() >= MAX_SEEN_LEASE_IDS
        {
            bail!("too many leases on this worker");
        }
        if !self.seen.insert(lease.lease_id.clone()) {
            bail!("lease_id was already used");
        }
        let deadline = now + Duration::from_secs(ttl);
        self.by_task
            .entry(lease.task_id.clone())
            .or_default()
            .push(ActiveLease {
                lease,
                deadline,
                uses: 0,
            });
        Ok(deadline)
    }

    /// Checks a live capability lease by exact reference without spending a use.
    pub fn check(
        &self,
        capability: &str,
        reference: &LeaseRef,
        now: Instant,
    ) -> anyhow::Result<()> {
        self.by_task
            .get(&reference.task_id)
            .into_iter()
            .flatten()
            .any(|active| active.permits(capability, Some(reference), now))
            .then_some(())
            .ok_or_else(|| anyhow!("no active lease for `{capability}`"))
    }

    /// Consumes one use of a live lease for `capability`. With a `reference`, task, principal
    /// and lease id must all match exactly.
    pub fn authorize(
        &mut self,
        capability: &str,
        reference: Option<&LeaseRef>,
        now: Instant,
    ) -> anyhow::Result<LeaseUse> {
        let found = self
            .by_task
            .values_mut()
            .flatten()
            .filter(|a| a.permits(capability, reference, now))
            .min_by_key(|a| a.deadline)
            .ok_or_else(|| anyhow!("no active lease for `{capability}`"))?;
        found.uses = found.uses.saturating_add(1);
        let used = LeaseUse {
            lease: found.lease.clone(),
            deadline: found.deadline,
            exhausted: found.lease.max_uses.is_some_and(|max| found.uses >= max),
        };
        if used.exhausted {
            self.revoke(&used.lease.lease_id);
        }
        Ok(used)
    }

    fn remove_where(&mut self, mut pred: impl FnMut(&ActiveLease) -> bool) -> Vec<TaskLease> {
        let mut removed = Vec::new();
        self.by_task.retain(|_, list| {
            list.retain(|a| {
                let drop = pred(a);
                if drop {
                    removed.push(a.lease.clone());
                }
                !drop
            });
            !list.is_empty()
        });
        removed
    }

    pub fn revoke(&mut self, lease_id: &str) -> Option<TaskLease> {
        self.remove_where(|a| a.lease.lease_id == lease_id).pop()
    }

    pub fn end_task(&mut self, task_id: &str) -> Vec<TaskLease> {
        self.by_task
            .remove(task_id)
            .map(|list| list.into_iter().map(|a| a.lease).collect())
            .unwrap_or_default()
    }

    /// Removes and returns leases past their deadline.
    pub fn sweep(&mut self, now: Instant) -> Vec<TaskLease> {
        self.remove_where(|a| a.deadline <= now)
    }

    pub fn clear(&mut self) -> Vec<TaskLease> {
        self.remove_where(|_| true)
    }

    pub fn active_count(&self) -> usize {
        self.by_task.values().map(Vec::len).sum()
    }
}

// ---------------------------------------------------------------------------
// Audit log
// ---------------------------------------------------------------------------

fn genesis() -> String {
    "0".repeat(64)
}

fn line_hash(line: &str) -> String {
    digest_hex(&ring::digest::digest(
        &ring::digest::SHA256,
        line.as_bytes(),
    ))
}

struct Chain {
    file: std::fs::File,
    seq: u64,
    prev: String,
}

/// Append-only JSONL (0600); every entry carries the SHA-256 of the previous line.
pub struct AuditChain {
    path: PathBuf,
    chain: Mutex<Chain>,
}

impl AuditChain {
    /// Opens or creates the log. A broken existing chain is an error.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let (seq, prev) = if path.exists() {
            verify_chain(path)?
        } else {
            (0, genesis())
        };
        let mut opts = std::fs::OpenOptions::new();
        opts.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts
            .open(path)
            .with_context(|| format!("failed to open audit log {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            chain: Mutex::new(Chain { file, seq, prev }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one entry and returns the new chain head. `detail` must not contain secrets.
    pub fn append(
        &self,
        event: &str,
        lease: Option<&TaskLease>,
        detail: Value,
    ) -> anyhow::Result<String> {
        let mut chain = self.chain.lock().unwrap_or_else(|p| p.into_inner());
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let line = serde_json::to_string(&json!({
            "seq": chain.seq + 1,
            "ts_ms": ts,
            "event": event,
            "lease_id": lease.map(|l| &l.lease_id),
            "task_id": lease.map(|l| &l.task_id),
            "principal": lease.map(|l| &l.principal),
            "capability": lease.map(|l| &l.capability),
            "detail": detail,
            "prev": chain.prev,
        }))?;
        chain
            .file
            .write_all(format!("{line}\n").as_bytes())
            .context("failed to append to the audit log")?;
        chain.seq += 1;
        chain.prev = line_hash(&line);
        Ok(chain.prev.clone())
    }
}

/// Checks sequence numbers and hash links; returns `(entry_count, head_hash)`.
/// Truncating the tail is only detectable by comparing the head with a copy kept elsewhere.
pub fn verify_chain(path: &Path) -> anyhow::Result<(u64, String)> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open audit log {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let (mut seq, mut prev) = (0u64, genesis());
    let mut raw = String::new();
    loop {
        raw.clear();
        if reader.read_line(&mut raw)? == 0 {
            return Ok((seq, prev));
        }
        let broken = || {
            anyhow!(
                "audit chain broken at entry {} of {}",
                seq + 1,
                path.display()
            )
        };
        let line = raw.strip_suffix('\n').ok_or_else(broken)?;
        let entry: Value = serde_json::from_str(line).map_err(|_| broken())?;
        if entry["seq"].as_u64() != Some(seq + 1) || entry["prev"].as_str() != Some(&prev) {
            return Err(broken());
        }
        seq += 1;
        prev = line_hash(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::identity::generate_ed25519_keypair;

    fn lease(id: &str, task: &str, cap: &str) -> TaskLease {
        TaskLease {
            lease_id: id.into(),
            task_id: task.into(),
            principal: "user:alice".into(),
            worker_id: "w1".into(),
            capability: cap.into(),
            issued_at: 1000,
            expires_at: 1600,
            max_uses: None,
            scope: None,
            signature: String::new(),
        }
    }

    fn grant(store: &mut LeaseStore, l: TaskLease, now: Instant) -> anyhow::Result<Instant> {
        store.grant(l, "w1", 900, &[], 1000, now)
    }

    #[test]
    fn grant_use_and_binding() {
        let (mut s, now) = (LeaseStore::new(), Instant::now());
        assert!(s.authorize("shell", None, now).is_err());
        grant(&mut s, lease("l1", "t1", "shell"), now).unwrap();
        assert!(s.authorize("files.read", None, now).is_err());
        assert!(s.authorize("shell", None, now).is_ok());
        let mut r = LeaseRef {
            task_id: "t1".into(),
            principal: "user:alice".into(),
            lease_id: "l1".into(),
        };
        assert!(s.authorize("shell", Some(&r), now).is_ok());
        r.principal = "user:mallory".into();
        assert!(s.authorize("shell", Some(&r), now).is_err());
        r.principal = "user:alice".into();
        r.task_id = "t2".into();
        assert!(s.authorize("shell", Some(&r), now).is_err());
    }

    #[test]
    fn exact_check_preserves_uses_and_rejects_unavailable_leases() {
        let mut store = LeaseStore::new();
        let now = Instant::now();
        let mut limited = lease("l1", "t1", "files.read");
        limited.max_uses = Some(1);
        let deadline = grant(&mut store, limited, now).unwrap();
        grant(&mut store, lease("l2", "t2", "files.read"), now).unwrap();
        let mut reference = LeaseRef {
            task_id: "t2".into(),
            principal: "user:alice".into(),
            lease_id: "l1".into(),
        };
        assert!(store.check("files.read", &reference, now).is_err());
        reference.task_id = "t1".into();
        assert!(store.check("files.read", &reference, deadline).is_err());
        assert!(store.check("files.read", &reference, now).is_ok());
        assert!(store.check("files.read", &reference, now).is_ok());
        assert!(
            store
                .authorize("files.read", Some(&reference), now)
                .unwrap()
                .exhausted
        );
        assert!(store.check("files.read", &reference, now).is_err());

        reference.task_id = "t2".into();
        reference.lease_id = "l2".into();
        assert!(store.check("files.read", &reference, now).is_ok());
        store.revoke("l2").unwrap();
        assert!(store.check("files.read", &reference, now).is_err());
    }

    #[test]
    fn max_uses_exhaustion_and_replay() {
        let (mut s, now) = (LeaseStore::new(), Instant::now());
        let mut l = lease("l1", "t1", "files.write");
        l.max_uses = Some(2);
        grant(&mut s, l.clone(), now).unwrap();
        assert!(!s.authorize("files.write", None, now).unwrap().exhausted);
        assert!(s.authorize("files.write", None, now).unwrap().exhausted);
        assert!(s.authorize("files.write", None, now).is_err());
        assert!(grant(&mut s, l, now).is_err(), "replayed lease id");
    }

    #[test]
    fn ttl_is_monotonic_and_capped() {
        let (mut s, now) = (LeaseStore::new(), Instant::now());
        // Requested 600 s, capped to 60.
        let deadline = s
            .grant(lease("l1", "t1", "shell"), "w1", 60, &[], 1000, now)
            .unwrap();
        assert_eq!(deadline, now + Duration::from_secs(60));
        // A lease that is partly elapsed only gets the remainder.
        let deadline = s
            .grant(lease("l2", "t1", "shell"), "w1", 900, &[], 1590, now)
            .unwrap();
        assert_eq!(deadline, now + Duration::from_secs(10));
        let later = now + Duration::from_secs(60);
        assert!(s.authorize("shell", None, later).is_err());
        assert_eq!(s.sweep(later).len(), 2);
        assert_eq!(s.active_count(), 0);
        assert!(
            s.grant(lease("l3", "t1", "shell"), "w1", 900, &[], 1600, now)
                .is_err()
        );
    }

    #[test]
    fn revoke_task_end_and_clear() {
        let (mut s, now) = (LeaseStore::new(), Instant::now());
        grant(&mut s, lease("l1", "t1", "shell"), now).unwrap();
        grant(&mut s, lease("l2", "t1", "files.read"), now).unwrap();
        grant(&mut s, lease("l3", "t2", "files.write"), now).unwrap();
        assert_eq!(s.end_task("t1").len(), 2);
        assert!(s.authorize("shell", None, now).is_err());
        assert!(s.revoke("l3").is_some());
        assert!(s.revoke("l3").is_none());
        grant(&mut s, lease("l4", "t3", "shell"), now).unwrap();
        assert_eq!(s.clear().len(), 1);
    }

    #[test]
    fn rejects_wrong_worker_capability_and_signature() {
        let (mut s, now) = (LeaseStore::new(), Instant::now());
        let mut l = lease("l1", "t1", "shell");
        l.worker_id = "w2".into();
        assert!(grant(&mut s, l, now).is_err());
        assert!(grant(&mut s, lease("l2", "t1", "root"), now).is_err());

        let (pkcs8, public) = generate_ed25519_keypair().unwrap();
        let keys = vec![b64_encode(&public)];
        let mut l = lease("l3", "t1", "shell");
        assert!(s.grant(l.clone(), "w1", 900, &keys, 1000, now).is_err());
        l.sign(&pkcs8).unwrap();
        let mut tampered = l.clone();
        tampered.capability = "files.write".into();
        assert!(s.grant(tampered, "w1", 900, &keys, 1000, now).is_err());
        assert!(s.grant(l, "w1", 900, &keys, 1000, now).is_ok());
    }

    #[test]
    fn scoped_lease_smoke() {
        let (mut s, now) = (LeaseStore::new(), Instant::now());
        let (pkcs8, public) = generate_ed25519_keypair().unwrap();
        let keys = vec![b64_encode(&public)];
        let mut l = lease("l1", "t1", "shell");
        l.scope = Some("/opt/data".into());
        assert!(grant(&mut s, l.clone(), now).is_err(), "unsigned v2");
        l.sign(&pkcs8).unwrap();
        let mut stripped = l.clone();
        stripped.scope = None;
        assert!(!stripped.verify(&keys[0]));
        s.grant(l, "w1", 900, &keys, 1000, now).unwrap();
        assert!(s.authorize("shell", None, now).is_err());
    }

    #[test]
    fn audit_chain_is_tamper_evident_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let log = AuditChain::open(&path).unwrap();
        log.append(
            "lease_granted",
            Some(&lease("l1", "t1", "shell")),
            json!({}),
        )
        .unwrap();
        log.append("lease_used", None, json!({})).unwrap();
        drop(log);
        let log = AuditChain::open(&path).unwrap();
        let head = log.append("lease_revoked", None, json!({})).unwrap();
        assert_eq!(verify_chain(&path).unwrap(), (3, head));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replacen("user:alice", "user:mallory", 1)).unwrap();
        assert!(verify_chain(&path).is_err(), "edited entry");
        assert!(AuditChain::open(&path).is_err());
        let without_middle: String = text
            .lines()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, l)| format!("{l}\n"))
            .collect();
        std::fs::write(&path, without_middle).unwrap();
        assert!(verify_chain(&path).is_err(), "removed entry");
    }

    // -----------------------------------------------------------------------------------------
    // MHLEASEv2 (path-scoped) security coverage
    // -----------------------------------------------------------------------------------------

    fn scoped(id: &str, cap: &str, scope: &str) -> TaskLease {
        let mut l = lease(id, "t1", cap);
        l.scope = Some(scope.into());
        l
    }

    #[test]
    fn v2_domain_separation_and_round_trip() {
        let (pkcs8, public) = generate_ed25519_keypair().unwrap();
        let key = b64_encode(&public);

        let mut v1 = lease("l1", "t1", "files.read");
        assert!(v1.signed_bytes().starts_with(b"MHLEASEv1"));
        v1.sign(&pkcs8).unwrap();
        assert!(v1.verify(&key), "v1 lease (scope: None) still verifies");

        let mut v2 = scoped("l2", "files.write", "/srv/projB");
        assert!(v2.signed_bytes().starts_with(b"MHLEASEv2"));
        v2.sign(&pkcs8).unwrap();
        assert!(v2.verify(&key));

        // Same fields, different domain: the signed bytes never collide.
        let mut as_v1 = v2.clone();
        as_v1.scope = None;
        assert_ne!(as_v1.signed_bytes(), v2.signed_bytes());
        assert!(
            !as_v1.verify(&key),
            "stripping the scope breaks the signature"
        );

        // A v1 signature cannot be upgraded into a scoped lease.
        let mut upgraded = v1.clone();
        upgraded.scope = Some("/".into());
        assert!(!upgraded.verify(&key));

        // Wrong key, empty and garbage signatures.
        let (_, other_public) = generate_ed25519_keypair().unwrap();
        assert!(!v2.verify(&b64_encode(&other_public)));
        let mut unsigned = v2.clone();
        unsigned.signature = String::new();
        assert!(!unsigned.verify(&key));
        unsigned.signature = "!!not-base64!!".into();
        assert!(!unsigned.verify(&key));
        assert!(!v2.verify("!!not-base64!!"));
    }

    #[test]
    fn v2_signature_fails_when_scope_is_tampered() {
        let (pkcs8, public) = generate_ed25519_keypair().unwrap();
        let key = b64_encode(&public);
        let mut l = scoped("l1", "files.write", "/srv/projB");
        l.sign(&pkcs8).unwrap();
        for evil in [
            "/srv/projB/..",
            "/srv/projB/../../etc",
            "/srv",
            "/",
            "/srv/projBB",
            "/srv/projB/",
            "/srv/projB\0",
            "/home/user/.ssh",
        ] {
            let mut t = l.clone();
            t.scope = Some(evil.into());
            assert!(!t.verify(&key), "tampered scope {evil:?} must not verify");
        }
        // Every other bound field is still covered under v2.
        let mut t = l.clone();
        t.capability = "shell".into();
        assert!(!t.verify(&key));
        let mut t = l.clone();
        t.max_uses = Some(5);
        assert!(!t.verify(&key));
        let mut t = l.clone();
        t.expires_at += 1;
        assert!(!t.verify(&key));
        let mut t = l.clone();
        t.worker_id = "w2".into();
        assert!(!t.verify(&key));

        // And the store refuses the tampered lease outright.
        let mut s = LeaseStore::new();
        let mut t = l.clone();
        t.scope = Some("/etc".into());
        assert!(
            s.grant(t, "w1", 900, &[key.clone()], 1000, Instant::now())
                .is_err()
        );
        assert!(s.grant(l, "w1", 900, &[key], 1000, Instant::now()).is_ok());
    }

    #[test]
    fn v1_json_backward_compatible() {
        let (pkcs8, public) = generate_ed25519_keypair().unwrap();
        let key = b64_encode(&public);
        let mut l = lease("l1", "t1", "shell");
        l.sign(&pkcs8).unwrap();
        let wire = serde_json::to_value(&l).unwrap();
        assert!(wire.get("scope").is_none(), "v1 wire form omits scope");

        // A v1 peer that never heard of `scope`.
        let legacy = json!({
            "lease_id": "l1", "task_id": "t1", "principal": "user:alice", "worker_id": "w1",
            "capability": "shell", "issued_at": 1000, "expires_at": 1600,
            "signature": l.signature,
        });
        let parsed: TaskLease = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.scope, None);
        assert_eq!(parsed.max_uses, None);
        assert!(parsed.verify(&key));

        let mut v2 = scoped("l2", "files.read", "/srv/x");
        v2.sign(&pkcs8).unwrap();
        let back: TaskLease = serde_json::from_str(&serde_json::to_string(&v2).unwrap()).unwrap();
        assert_eq!(back, v2);
        assert!(back.verify(&key));

        let mut unknown = serde_json::to_value(&v2).unwrap();
        unknown["scope_v3"] = json!("/");
        assert!(serde_json::from_value::<TaskLease>(unknown).is_err());
    }

    #[test]
    fn v2_grant_validation_table() {
        let (pkcs8, public) = generate_ed25519_keypair().unwrap();
        let keys = vec![b64_encode(&public)];
        let long = format!("/{}", "a".repeat(MAX_SCOPE_LEN));
        let cases: Vec<(TaskLease, bool, &str)> = vec![
            (scoped("a", "files.read", "/srv/x"), true, "read scope"),
            (scoped("b", "files.write", "/srv/x"), true, "write scope"),
            (scoped("c", "shell", "/srv/x"), true, "shell scope"),
            (scoped("d", "files.read", "srv/x"), false, "relative"),
            (
                scoped("e", "files.read", "/srv/../etc"),
                false,
                "parent dir",
            ),
            (scoped("f", "files.read", "/srv/x\n"), false, "control char"),
            (scoped("g", "files.read", &long), false, "too long"),
            (
                scoped("h", "action:deploy", "/srv/x"),
                false,
                "action cannot be scoped",
            ),
        ];
        let mut s = LeaseStore::new();
        for (mut l, ok, why) in cases {
            l.sign(&pkcs8).unwrap();
            let got = s.grant(l, "w1", 900, &keys, 1000, Instant::now());
            assert_eq!(got.is_ok(), ok, "{why}: {got:?}");
        }
        // Scoped leases never authorize a bare capability, and end with their task.
        let now = Instant::now();
        assert!(s.authorize("files.read", None, now).is_err());
        assert!(s.authorize("shell", None, now).is_err());
        let ended = s.end_task("t1");
        assert_eq!(ended.len(), 3);
        assert!(ended.iter().all(|l| l.scope.as_deref() == Some("/srv/x")));
        assert_eq!(s.active_count(), 0);

        // Without trusted keys a v2 lease is refused even if signed.
        let mut l = scoped("z", "files.read", "/srv/x");
        l.sign(&pkcs8).unwrap();
        let err = s.grant(l, "w1", 900, &[], 1000, now).unwrap_err();
        assert!(err.to_string().contains("trusted"), "{err}");
    }
}
