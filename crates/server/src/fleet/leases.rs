//! Server side of task-scoped leases (G15): signing key and grant/revoke RPCs.
//! The worker is the enforcer; the server only issues short-lived, signed requests.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow};
use harness_core::lease::TaskLease;
use harness_core::policy::{is_valid_capability, write_atomic_private};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::Deserialize;
use serde_json::{Value, json};

use super::server::AdminCore;
use crate::fleet::identity::generate_ed25519_keypair;
use crate::fleet::proto::{b64_decode, b64_encode, random_hex_secure};

const DEFAULT_TTL_SECS: u64 = 300;
const MAX_TTL_SECS: u64 = 86_400;

type ApiError = (u16, String);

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
    async fn lease_rpc(&self, id: &str, method: &str, params: Value) -> Result<Value, ApiError> {
        let handle = self
            .live_worker(id)
            .ok_or_else(|| (404, format!("worker `{id}` is not online")))?;
        tokio::time::timeout(Duration::from_secs(10), handle.rpc.request(method, params))
            .await
            .map_err(|_| (504, "worker did not answer in time".to_string()))?
            .map_err(|err| {
                let msg = format!("{err:#}");
                let status = if msg.contains("denied") { 403 } else { 502 };
                (status, msg)
            })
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
        let reply = self
            .lease_rpc(worker_id, "worker/lease_grant", params)
            .await?;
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
        self.lease_rpc(worker_id, "worker/lease_grant", params)
            .await?;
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
        Ok(json!({ "lease_id": lease_id, "revoked": reply.get("revoked") }))
    }
}
