//! Server side of task-scoped leases (G15): signing key and grant/revoke RPCs.
//! The worker is the enforcer; the server only issues short-lived, signed requests.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow};
use harness_core::lease::{LeaseRef, TaskLease};
use harness_core::policy::{is_valid_capability, write_atomic_private};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::Deserialize;
use serde_json::{Value, json};

use super::server::AdminCore;
use crate::fleet::identity::generate_ed25519_keypair;
use crate::fleet::proto::{b64_decode, b64_encode, random_hex_secure};

const DEFAULT_TTL_SECS: u64 = 300;
const MAX_TTL_SECS: u64 = 86_400;
const MAX_RECORDED_LEASES: usize = 2048;

type ApiError = (u16, String);

/// Server-recorded metadata of an authorized lease grant on a live worker connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordedLeaseGrant {
    pub lease_id: String,
    pub task_id: String,
    pub principal: String,
    pub worker_id: String,
    pub worker_conn_id: u64,
    pub capability: String,
    pub expires_at: u64,
    pub scoped: bool,
    pub revoked: bool,
}

/// In-memory ledger of server-issued worker lease grants, used to resolve and re-verify
/// exact trusted [`LeaseRef`]s without ever borrowing another task's lease or minting one.
#[derive(Debug, Default)]
pub(super) struct LeaseLedger {
    grants: Mutex<HashMap<String, RecordedLeaseGrant>>,
}

impl LeaseLedger {
    fn grant_matches(
        grant: &RecordedLeaseGrant,
        worker_id: &str,
        worker_conn_id: u64,
        principal: &str,
        task_id: &str,
        capability: &str,
        now: u64,
    ) -> bool {
        !grant.revoked
            && !grant.scoped
            && grant.expires_at > now
            && grant.worker_id == worker_id
            && grant.worker_conn_id == worker_conn_id
            && grant.principal == principal
            && grant.task_id == task_id
            && grant.capability == capability
    }

    pub(crate) fn record(&self, grant: RecordedLeaseGrant, now: u64) {
        let mut map = self.grants.lock().expect("lease ledger lock poisoned");
        map.retain(|_, g| !g.revoked && g.expires_at > now);
        if map.len() >= MAX_RECORDED_LEASES
            && let Some(oldest_key) = map
                .iter()
                .min_by_key(|(k, g)| (g.expires_at, (*k).clone()))
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        }
        map.insert(grant.lease_id.clone(), grant);
    }

    pub(crate) fn revoke(&self, worker_id: &str, lease_id: &str) -> bool {
        let mut map = self.grants.lock().expect("lease ledger lock poisoned");
        if let Some(existing) = map.get_mut(lease_id)
            && existing.worker_id == worker_id
        {
            existing.revoked = true;
            map.remove(lease_id);
            return true;
        }
        false
    }

    /// Resolves an exact trusted [`LeaseRef`] for `(worker_id, worker_conn_id, principal, task_id, capability)`.
    ///
    /// Never borrows a lease belonging to another task, principal, worker, connection, or capability,
    /// and never selects a path-scoped v2 lease as a plain capability grant.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_for_call(
        &self,
        worker_id: &str,
        worker_conn_id: u64,
        principal: &str,
        task_id: &str,
        requested_lease_id: Option<&str>,
        capability: &str,
        now: u64,
    ) -> Result<Option<LeaseRef>, &'static str> {
        let map = self.grants.lock().expect("lease ledger lock poisoned");
        if let Some(req_id) = requested_lease_id {
            let Some(grant) = map.get(req_id) else {
                return Err("requested lease is unknown or revoked");
            };
            if !Self::grant_matches(
                grant,
                worker_id,
                worker_conn_id,
                principal,
                task_id,
                capability,
                now,
            ) {
                return Err("requested lease is expired, scoped, or does not match target/grant");
            }
            return Ok(Some(LeaseRef {
                task_id: grant.task_id.clone(),
                principal: grant.principal.clone(),
                lease_id: grant.lease_id.clone(),
            }));
        }
        let best = map
            .values()
            .filter(|g| {
                Self::grant_matches(
                    g,
                    worker_id,
                    worker_conn_id,
                    principal,
                    task_id,
                    capability,
                    now,
                )
            })
            .max_by(|a, b| {
                a.expires_at
                    .cmp(&b.expires_at)
                    .then_with(|| a.lease_id.cmp(&b.lease_id))
            });
        Ok(best.map(|g| LeaseRef {
            task_id: g.task_id.clone(),
            principal: g.principal.clone(),
            lease_id: g.lease_id.clone(),
        }))
    }

    /// Re-verifies that `lease_ref` is still active, unrevoked, and matches the pinned target.
    pub(crate) fn verify_lease(
        &self,
        worker_id: &str,
        worker_conn_id: u64,
        capability: &str,
        lease_ref: &LeaseRef,
        now: u64,
    ) -> Result<(), &'static str> {
        let map = self.grants.lock().expect("lease ledger lock poisoned");
        let Some(grant) = map.get(&lease_ref.lease_id) else {
            return Err("lease is unknown or revoked");
        };
        if !Self::grant_matches(
            grant,
            worker_id,
            worker_conn_id,
            &lease_ref.principal,
            &lease_ref.task_id,
            capability,
            now,
        ) {
            return Err("lease is no longer valid for this worker/task/capability");
        }
        Ok(())
    }
}

pub(super) struct LeaseKey {
    pkcs8: Vec<u8>,
    pub(super) public_b64: String,
}

impl LeaseKey {
    /// Loads or creates `lease-key.pk8` beside the token store; ephemeral without one.
    pub(super) fn open(token_store: Option<&Path>) -> anyhow::Result<Self> {
        let path = token_store.map(|p| p.with_file_name("lease-key.pk8"));
        let pkcs8 = match &path {
            Some(path) if path.exists() => {
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                b64_decode(text.trim())
                    .ok_or_else(|| anyhow!("corrupt lease key {}", path.display()))?
            }
            _ => {
                let (pkcs8, _) = generate_ed25519_keypair()?;
                let pkcs8 = pkcs8.to_vec();
                if let Some(path) = &path {
                    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent)?;
                    }
                    write_atomic_private(path, b64_encode(&pkcs8).as_bytes())?;
                }
                pkcs8
            }
        };
        let pair =
            Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| anyhow!("invalid lease signing key"))?;
        Ok(Self {
            public_b64: b64_encode(pair.public_key().as_ref()),
            pkcs8,
        })
    }
}

/// Body of `POST /api/workers/:id/leases`. The owner is not client supplied.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseGrantRequest {
    pub task_id: String,
    pub capability: String,
    pub ttl_secs: Option<u64>,
    pub max_uses: Option<u32>,
}

impl AdminCore {
    async fn lease_rpc_with_conn(
        &self,
        id: &str,
        method: &str,
        params: Value,
    ) -> Result<(u64, Value), ApiError> {
        let handle = self
            .live_worker(id)
            .ok_or_else(|| (404, format!("worker `{id}` is not online")))?;
        let conn_id = handle.conn_id;
        let reply =
            tokio::time::timeout(Duration::from_secs(10), handle.rpc.request(method, params))
                .await
                .map_err(|_| (504, "worker did not answer in time".to_string()))?
                .map_err(|err| {
                    let msg = format!("{err:#}");
                    let status = if msg.contains("denied") { 403 } else { 502 };
                    (status, msg)
                })?;
        Ok((conn_id, reply))
    }

    async fn lease_rpc(&self, id: &str, method: &str, params: Value) -> Result<Value, ApiError> {
        self.lease_rpc_with_conn(id, method, params)
            .await
            .map(|(_, reply)| reply)
    }

    pub async fn grant_lease(
        &self,
        worker_id: &str,
        principal: String,
        request: LeaseGrantRequest,
    ) -> Result<Value, ApiError> {
        let ttl = request.ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
        if !(1..=MAX_TTL_SECS).contains(&ttl) {
            return Err((400, format!("ttl_secs must be 1..={MAX_TTL_SECS}")));
        }
        if request.task_id.trim().is_empty() || request.task_id.len() > 128 {
            return Err((400, "task_id must be 1..=128 bytes".to_string()));
        }
        if !is_valid_capability(&request.capability) {
            return Err((
                400,
                "capability must be files.read, files.write, shell or action:<name>".to_string(),
            ));
        }
        if request.max_uses == Some(0) {
            return Err((400, "max_uses must be positive".to_string()));
        }
        let internal = |err: anyhow::Error| (500, format!("{err:#}"));
        let issued_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut lease = TaskLease {
            lease_id: format!("ls_{}", random_hex_secure(16).map_err(internal)?),
            task_id: request.task_id,
            principal,
            worker_id: worker_id.to_string(),
            capability: request.capability,
            issued_at,
            expires_at: issued_at + ttl,
            max_uses: request.max_uses,
            scope: None,
            signature: String::new(),
        };
        lease.sign(&self.fleet.lease_key.pkcs8).map_err(internal)?;
        let params = serde_json::to_value(&lease).map_err(|e| internal(e.into()))?;
        let (worker_conn_id, reply) = self
            .lease_rpc_with_conn(worker_id, "worker/lease_grant", params)
            .await?;
        self.fleet.lease_ledger.record(
            RecordedLeaseGrant {
                lease_id: lease.lease_id.clone(),
                task_id: lease.task_id.clone(),
                principal: lease.principal.clone(),
                worker_id: lease.worker_id.clone(),
                worker_conn_id,
                capability: lease.capability.clone(),
                expires_at: lease.expires_at,
                scoped: false,
                revoked: false,
            },
            issued_at,
        );
        Ok(json!({
            "lease_id": lease.lease_id,
            "task_id": lease.task_id,
            "principal": lease.principal,
            "capability": lease.capability,
            "expires_at": lease.expires_at,
            "ttl_secs": reply.get("ttl_secs"),
            "audit_head": reply.get("audit_head"),
            "lease_pubkey": self.fleet.lease_key.public_b64,
        }))
    }

    /// L3 scope escape: signs a path-scoped `MHLEASEv2` lease for one running task and hands it
    /// to the worker, whose local policy remains the ceiling. Only called after a human approval.
    pub(crate) async fn grant_scoped_lease(
        &self,
        worker_id: &str,
        task_id: &str,
        principal: String,
        write: bool,
        scope: &str,
        ttl_secs: u64,
    ) -> Result<String, ApiError> {
        let internal = |err: anyhow::Error| (500, format!("{err:#}"));
        let issued_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let capability = if write {
            harness_core::policy::CAP_FILES_WRITE
        } else {
            harness_core::policy::CAP_FILES_READ
        };
        let mut lease = TaskLease {
            lease_id: format!("ls_{}", random_hex_secure(16).map_err(internal)?),
            task_id: task_id.to_string(),
            principal,
            worker_id: worker_id.to_string(),
            capability: capability.to_string(),
            issued_at,
            expires_at: issued_at + ttl_secs.clamp(1, 3600),
            max_uses: None,
            scope: Some(scope.to_string()),
            signature: String::new(),
        };
        lease.sign(&self.fleet.lease_key.pkcs8).map_err(internal)?;
        let params = serde_json::to_value(&lease).map_err(|e| internal(e.into()))?;
        let (worker_conn_id, _) = self
            .lease_rpc_with_conn(worker_id, "worker/lease_grant", params)
            .await?;
        self.fleet.lease_ledger.record(
            RecordedLeaseGrant {
                lease_id: lease.lease_id.clone(),
                task_id: lease.task_id.clone(),
                principal: lease.principal.clone(),
                worker_id: lease.worker_id.clone(),
                worker_conn_id,
                capability: lease.capability.clone(),
                expires_at: lease.expires_at,
                scoped: true,
                revoked: false,
            },
            issued_at,
        );
        Ok(lease.lease_id)
    }

    pub async fn revoke_lease(&self, worker_id: &str, lease_id: &str) -> Result<Value, ApiError> {
        let reply = self
            .lease_rpc(
                worker_id,
                "worker/lease_revoke",
                json!({ "lease_id": lease_id }),
            )
            .await?;
        self.fleet.lease_ledger.revoke(worker_id, lease_id);
        Ok(json!({ "lease_id": lease_id, "revoked": reply.get("revoked") }))
    }
}
