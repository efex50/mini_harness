//! Ed25519 worker cryptographic identity primitives and credential file management (G13).

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

use crate::fleet::proto::{
    b64_decode, b64_encode, build_auth_transcript, constant_time_eq, random_hex_secure,
    validate_worker_id,
};

pub const WORKER_CREDENTIAL_VERSION: u32 = 1;
const MAX_ID_PART_LEN: usize = 24;
static TEMP_SAVE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Persisted Ed25519 identity credential for an enrolled/activated worker (`worker-identity.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerCredentialFile {
    pub version: u32,
    pub worker_id: String,
    pub server: String,
    pub pkcs8_b64: String,
    pub pubkey_b64: String,
    pub created_at: u64,
}

/// Generates a fresh Ed25519 keypair, returning `(pkcs8_bytes, raw_pubkey_32_bytes)`.
pub fn generate_ed25519_keypair() -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| anyhow::anyhow!("failed to generate Ed25519 keypair"))?;
    let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| anyhow::anyhow!("failed to parse generated Ed25519 PKCS#8 keypair"))?;
    Ok((
        pkcs8.as_ref().to_vec(),
        keypair.public_key().as_ref().to_vec(),
    ))
}

/// Extracts the 32-byte raw Ed25519 public key from a PKCS#8 v1/v2 private key document.
pub fn pubkey_from_pkcs8(pkcs8: &[u8]) -> anyhow::Result<Vec<u8>> {
    let keypair = Ed25519KeyPair::from_pkcs8(pkcs8)
        .map_err(|_| anyhow::anyhow!("invalid Ed25519 PKCS#8 private key"))?;
    Ok(keypair.public_key().as_ref().to_vec())
}

/// Builds the domain-separated transcript bytes signed during worker challenge-response auth.
pub fn auth_transcript(
    worker_id: &str,
    challenge: &str,
    nonce: &str,
    new_pubkey: Option<&str>,
) -> Vec<u8> {
    build_auth_transcript(worker_id, challenge, nonce, new_pubkey)
}

/// Signs the worker auth transcript using the base64-encoded PKCS#8 Ed25519 private key.
pub fn sign_auth_challenge(
    pkcs8_b64: &str,
    worker_id: &str,
    challenge: &str,
    nonce: &str,
    new_pubkey: Option<&str>,
) -> anyhow::Result<String> {
    let pkcs8 = b64_decode(pkcs8_b64)
        .ok_or_else(|| anyhow::anyhow!("invalid base64 Ed25519 PKCS#8 private key"))?;
    let keypair = Ed25519KeyPair::from_pkcs8(&pkcs8)
        .map_err(|_| anyhow::anyhow!("invalid Ed25519 PKCS#8 private key"))?;
    let msg = auth_transcript(worker_id, challenge, nonce, new_pubkey);
    let sig = keypair.sign(&msg);
    Ok(b64_encode(sig.as_ref()))
}

/// Validates and decodes a base64-encoded 32-byte raw Ed25519 public key.
pub fn validate_pubkey_b64(pubkey_b64: &str) -> anyhow::Result<[u8; 32]> {
    let bytes = b64_decode(pubkey_b64)
        .ok_or_else(|| anyhow::anyhow!("invalid base64 Ed25519 public key"))?;
    let arr: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
        anyhow::anyhow!(
            "invalid Ed25519 public key length: expected 32 bytes, got {}",
            v.len()
        )
    })?;
    Ok(arr)
}

/// Computes a human-readable fingerprint of a 32-byte raw Ed25519 public key.
///
/// Uses the first 8 bytes of SHA-256 formatted as 16 uppercase hex characters (`XXXX-XXXX-XXXX-XXXX`).
pub fn pubkey_fingerprint(raw_pubkey: &[u8; 32]) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, raw_pubkey);
    let bytes = &hash.as_ref()[..8];
    format!(
        "{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]
    )
}

/// Decodes a base64-encoded 32-byte Ed25519 public key and computes its fingerprint.
pub fn pubkey_fingerprint_from_b64(pubkey_b64: &str) -> anyhow::Result<String> {
    let raw = validate_pubkey_b64(pubkey_b64)?;
    Ok(pubkey_fingerprint(&raw))
}

/// Verifies a base64-encoded Ed25519 signature over the worker auth transcript.
pub fn verify_auth_signature(
    pubkey_b64: &str,
    worker_id: &str,
    challenge: &str,
    nonce: &str,
    new_pubkey: Option<&str>,
    sig_b64: &str,
) -> anyhow::Result<()> {
    let pubkey = validate_pubkey_b64(pubkey_b64)?;
    let sig =
        b64_decode(sig_b64).ok_or_else(|| anyhow::anyhow!("invalid base64 Ed25519 signature"))?;
    if sig.len() != 64 {
        bail!(
            "invalid Ed25519 signature length: expected 64 bytes, got {}",
            sig.len()
        );
    }
    let msg = auth_transcript(worker_id, challenge, nonce, new_pubkey);
    UnparsedPublicKey::new(&ED25519, &pubkey)
        .verify(&msg, &sig)
        .map_err(|_| anyhow::anyhow!("Ed25519 signature verification failed"))
}

/// Returns the default path for `worker-identity.json`:
/// `$MINI_HARNESS_CONFIG_DIR/worker-identity.json`
/// -> `$XDG_CONFIG_HOME/mini_harness/worker-identity.json`
/// -> `$HOME/.config/mini_harness/worker-identity.json`.
pub fn default_worker_identity_path() -> PathBuf {
    resolve_worker_identity_path(
        std::env::var_os("MINI_HARNESS_CONFIG_DIR").as_deref(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn non_empty_os_str(val: Option<&OsStr>) -> Option<&OsStr> {
    val.filter(|s| !s.to_string_lossy().trim().is_empty())
}

fn resolve_worker_identity_path(
    override_dir: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    if let Some(dir) = non_empty_os_str(override_dir) {
        return PathBuf::from(dir).join("worker-identity.json");
    }
    if let Some(xdg) = non_empty_os_str(xdg_config_home) {
        return PathBuf::from(xdg)
            .join("mini_harness")
            .join("worker-identity.json");
    }
    if let Some(home_dir) = non_empty_os_str(home) {
        return PathBuf::from(home_dir)
            .join(".config")
            .join("mini_harness")
            .join("worker-identity.json");
    }
    PathBuf::from(".mini_harness").join("worker-identity.json")
}

fn verify_secure_file_permissions(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)
            .with_context(|| format!("failed to stat worker credential file {path:?}"))?;
        let mode = meta.permissions().mode();
        if (mode & 0o077) != 0 {
            bail!(
                "refusing to load worker credential file {path:?} with insecure permissions {:04o} (must be 0600 or stricter)",
                mode & 0o777
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Loads and validates a persisted `WorkerCredentialFile`.
///
/// Returns `Ok(None)` if the file does not exist. Refuses insecure file permissions on Unix
/// and verifies that `version == 1`, `worker_id` is valid, and `pubkey_b64` matches `pkcs8_b64`.
pub fn load_credential_file(path: &Path) -> anyhow::Result<Option<WorkerCredentialFile>> {
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("failed to stat worker credential {path:?}"));
        }
    }
    verify_secure_file_permissions(path)?;
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read worker credential file {path:?}"))?;
    let cred: WorkerCredentialFile = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse worker credential file {path:?}"))?;
    if cred.version != WORKER_CREDENTIAL_VERSION {
        bail!(
            "unsupported worker credential version {} in {path:?}",
            cred.version
        );
    }
    if cred.worker_id.trim().is_empty() {
        bail!("worker credential file {path:?} has an empty worker_id");
    }
    validate_worker_id(&cred.worker_id)
        .with_context(|| format!("worker credential file {path:?} has invalid worker_id"))?;
    let pkcs8 = b64_decode(&cred.pkcs8_b64)
        .ok_or_else(|| anyhow::anyhow!("invalid base64 pkcs8_b64 in {path:?}"))?;
    let derived_pubkey = pubkey_from_pkcs8(&pkcs8)
        .with_context(|| format!("invalid Ed25519 pkcs8_b64 in {path:?}"))?;
    let stored_pubkey = validate_pubkey_b64(&cred.pubkey_b64)
        .with_context(|| format!("invalid pubkey_b64 in {path:?}"))?;
    if !constant_time_eq(&derived_pubkey, &stored_pubkey) {
        bail!("worker credential file {path:?} pubkey_b64 does not match pkcs8_b64");
    }
    Ok(Some(cred))
}

/// Atomically persists a `WorkerCredentialFile` with `0600` permissions on Unix.
pub fn save_credential_file(path: &Path, cred: &WorkerCredentialFile) -> anyhow::Result<()> {
    let mut json =
        serde_json::to_vec_pretty(cred).context("failed to serialize worker credential file")?;
    json.push(b'\n');

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)
                .with_context(|| format!("failed to create credential directory {p:?}"))?;
            p
        }
        _ => Path::new("."),
    };
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("worker-identity.json");
    let seq = TEMP_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let write_res = (|| -> anyhow::Result<()> {
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("failed to open temp credential file {tmp_path:?}"))?;
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("failed to rename {tmp_path:?} to {path:?}"))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

/// Sanitizes an arbitrary worker/host name segment to `[a-z0-9-]`, collapsing and trimming `-`.
pub fn sanitize_id_part(raw: &str, fallback: &str, max_len: usize) -> String {
    if max_len == 0 {
        return String::new();
    }
    let clean = sanitize_raw_part(raw, max_len);
    if !clean.is_empty() {
        return clean;
    }
    sanitize_raw_part(fallback, max_len)
}

fn sanitize_raw_part(raw: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    let mut prev_hyphen = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if out.len() >= max_len {
                break;
            }
            out.push(ch.to_ascii_lowercase());
            prev_hyphen = false;
        } else if !prev_hyphen {
            if out.len() >= max_len {
                break;
            }
            out.push('-');
            prev_hyphen = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Builds a server-assigned registered worker ID of the form `<workerPart>-<hostPart>-<6hex>`.
pub fn build_registered_worker_id(
    worker_name: Option<&str>,
    hostname: &str,
) -> anyhow::Result<String> {
    let worker_part = sanitize_id_part(worker_name.unwrap_or(""), "worker", MAX_ID_PART_LEN);
    let host_part = sanitize_id_part(hostname, "host", MAX_ID_PART_LEN);
    let random6hex = random_hex_secure(3)?;
    let id = format!("{worker_part}-{host_part}-{random6hex}");
    validate_worker_id(&id)?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::TempDir;

    fn make_cred(worker_id: &str, server: &str) -> WorkerCredentialFile {
        let (pkcs8, pubkey) = generate_ed25519_keypair().unwrap();
        WorkerCredentialFile {
            version: WORKER_CREDENTIAL_VERSION,
            worker_id: worker_id.to_string(),
            server: server.to_string(),
            pkcs8_b64: b64_encode(&pkcs8),
            pubkey_b64: b64_encode(&pubkey),
            created_at: 1_700_000_000,
        }
    }

    #[test]
    fn keygen_sign_verify_and_tamper_checks() {
        let (pkcs8, pubkey) = generate_ed25519_keypair().unwrap();
        assert_eq!(pubkey.len(), 32);
        assert_eq!(pubkey_from_pkcs8(&pkcs8).unwrap(), pubkey);

        let pkcs8_b64 = b64_encode(&pkcs8);
        let pubkey_b64 = b64_encode(&pubkey);
        let (_, other_pub) = generate_ed25519_keypair().unwrap();
        let other_pub_b64 = b64_encode(&other_pub);

        let sig =
            sign_auth_challenge(&pkcs8_b64, "w-host-abc123", "chal-1", "nonce-1", None).unwrap();
        verify_auth_signature(
            &pubkey_b64,
            "w-host-abc123",
            "chal-1",
            "nonce-1",
            None,
            &sig,
        )
        .unwrap();

        // Wrong worker_id fails.
        assert!(
            verify_auth_signature(
                &pubkey_b64,
                "w-other-abc123",
                "chal-1",
                "nonce-1",
                None,
                &sig
            )
            .is_err()
        );
        // Wrong challenge fails.
        assert!(
            verify_auth_signature(
                &pubkey_b64,
                "w-host-abc123",
                "chal-2",
                "nonce-1",
                None,
                &sig
            )
            .is_err()
        );
        // Wrong nonce fails.
        assert!(
            verify_auth_signature(
                &pubkey_b64,
                "w-host-abc123",
                "chal-1",
                "nonce-2",
                None,
                &sig
            )
            .is_err()
        );
        // Wrong pubkey fails.
        assert!(
            verify_auth_signature(
                &other_pub_b64,
                "w-host-abc123",
                "chal-1",
                "nonce-1",
                None,
                &sig
            )
            .is_err()
        );
        // Tampered signature fails.
        let mut sig_bytes = b64_decode(&sig).unwrap();
        sig_bytes[0] ^= 0xff;
        let bad_sig = b64_encode(&sig_bytes);
        assert!(
            verify_auth_signature(
                &pubkey_b64,
                "w-host-abc123",
                "chal-1",
                "nonce-1",
                None,
                &bad_sig
            )
            .is_err()
        );

        // Rotate transcript includes new_pubkey and must not cross-verify with non-rotate or other pubkey.
        let rot_sig = sign_auth_challenge(
            &pkcs8_b64,
            "w-host-abc123",
            "chal-r",
            "nonce-r",
            Some(&other_pub_b64),
        )
        .unwrap();
        verify_auth_signature(
            &pubkey_b64,
            "w-host-abc123",
            "chal-r",
            "nonce-r",
            Some(&other_pub_b64),
            &rot_sig,
        )
        .unwrap();
        assert!(
            verify_auth_signature(
                &pubkey_b64,
                "w-host-abc123",
                "chal-r",
                "nonce-r",
                None,
                &rot_sig
            )
            .is_err()
        );
        assert!(
            verify_auth_signature(
                &pubkey_b64,
                "w-host-abc123",
                "chal-r",
                "nonce-r",
                Some(&pubkey_b64),
                &rot_sig
            )
            .is_err()
        );
    }

    #[test]
    fn credential_file_atomic_save_load_and_validation() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join("worker-identity.json");
        assert!(load_credential_file(&path).unwrap().is_none());

        let cred = make_cred("build-srv-1a2b3c", "127.0.0.1:7878");
        save_credential_file(&path, &cred).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = load_credential_file(&path).unwrap().unwrap();
        assert_eq!(loaded, cred);

        // Mismatched pubkey_b64 rejected.
        let mut bad_pub = cred.clone();
        let (_, other_pub) = generate_ed25519_keypair().unwrap();
        bad_pub.pubkey_b64 = b64_encode(&other_pub);
        save_credential_file(&path, &bad_pub).unwrap();
        assert!(load_credential_file(&path).is_err());

        // Unsupported version rejected.
        let mut bad_ver = cred.clone();
        bad_ver.version = 2;
        save_credential_file(&path, &bad_ver).unwrap();
        assert!(load_credential_file(&path).is_err());

        // Empty worker_id rejected.
        let mut bad_id = cred.clone();
        bad_id.worker_id = "   ".to_string();
        save_credential_file(&path, &bad_id).unwrap();
        assert!(load_credential_file(&path).is_err());

        // Insecure permissions rejected on Unix.
        save_credential_file(&path, &cred).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load_credential_file(&path).is_err());
        }
    }

    #[test]
    fn default_worker_identity_path_precedence() {
        assert_eq!(
            resolve_worker_identity_path(
                Some(&OsString::from("/cfg")),
                Some(&OsString::from("/xdg")),
                Some(&OsString::from("/home/u")),
            ),
            PathBuf::from("/cfg/worker-identity.json")
        );
        assert_eq!(
            resolve_worker_identity_path(
                None,
                Some(&OsString::from("/xdg")),
                Some(&OsString::from("/home/u")),
            ),
            PathBuf::from("/xdg/mini_harness/worker-identity.json")
        );
        assert_eq!(
            resolve_worker_identity_path(None, None, Some(&OsString::from("/home/u"))),
            PathBuf::from("/home/u/.config/mini_harness/worker-identity.json")
        );
    }

    #[test]
    fn sanitize_and_build_registered_worker_id() {
        assert_eq!(sanitize_id_part("Build_01!", "worker", 24), "build-01");
        assert_eq!(sanitize_id_part("---___---", "worker", 24), "worker");
        assert_eq!(
            sanitize_id_part("my--server.local", "host", 24),
            "my-server-local"
        );
        assert_eq!(sanitize_id_part("abc-def", "worker", 4), "abc");

        let id1 = build_registered_worker_id(Some("Build Box"), "Efe_Server.local").unwrap();
        let id2 = build_registered_worker_id(Some("Build Box"), "Efe_Server.local").unwrap();
        assert!(id1.starts_with("build-box-efe-server-local-"));
        assert_ne!(id1, id2);
        let suffix = id1.rsplit('-').next().unwrap();
        assert_eq!(suffix.len(), 6);
        assert!(suffix.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        validate_worker_id(&id1).unwrap();

        let fallback_id = build_registered_worker_id(None, "!!!").unwrap();
        assert!(fallback_id.starts_with("worker-host-"));
        validate_worker_id(&fallback_id).unwrap();
    }

    #[test]
    fn pubkey_fingerprint_deterministic_and_b64_roundtrip() {
        let raw = [0x42u8; 32];
        let fp1 = pubkey_fingerprint(&raw);
        let fp2 = pubkey_fingerprint(&raw);
        assert_eq!(fp1, fp2);
        assert_eq!(fp1.len(), 19);
        let parts: Vec<&str> = fp1.split('-').collect();
        assert_eq!(parts.len(), 4);
        for part in parts {
            assert_eq!(part.len(), 4);
            assert!(part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F')));
        }

        let b64 = b64_encode(&raw);
        assert_eq!(pubkey_fingerprint_from_b64(&b64).unwrap(), fp1);

        let (_, kp_pub) = generate_ed25519_keypair().unwrap();
        let kp_raw: [u8; 32] = kp_pub.as_slice().try_into().unwrap();
        let kp_b64 = b64_encode(&kp_raw);
        assert_eq!(
            pubkey_fingerprint_from_b64(&kp_b64).unwrap(),
            pubkey_fingerprint(&kp_raw)
        );

        assert!(pubkey_fingerprint_from_b64("not-valid-b64!").is_err());
        assert!(pubkey_fingerprint_from_b64(&b64_encode(&[1u8; 16])).is_err());
    }
}
