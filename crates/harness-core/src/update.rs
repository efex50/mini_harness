//! Signed binary update manifests (F8/R9).
//!
//! The update manifest is a small JSON document signed offline with Ed25519 over its
//! **exact bytes**. The server never holds a signing key, so a compromised fleet server
//! cannot push a malicious binary: the worker only installs artifacts that verify against
//! one of the compiled-in public keys.
//!
//! Rejection rules (all enforced here, before a single byte is written):
//! - a bad or missing signature,
//! - an expired (or not-yet-valid) manifest,
//! - `version <= current` unless the signed manifest sets `allow_downgrade`,
//! - a current version below `min_from`,
//! - an artifact whose size or SHA-256 does not match.

use std::cmp::Ordering;
use std::fmt::Write as _;

use anyhow::{Context, bail};
use ring::signature::{ED25519, Ed25519KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

use crate::fleet::proto::b64_decode;

/// Compiled-in update verification keys. Rotation keeps one old key valid while the next
/// release is signed with the second key. A key of all zeroes is treated as "not configured".
///
/// Release builds must replace these placeholders with real public keys.
pub const UPDATE_PUBKEYS: [[u8; 32]; 2] = [[0u8; 32]; 2];

/// Hard cap for a manifest document before it is parsed.
pub const UPDATE_MANIFEST_MAX_BYTES: usize = 64 * 1024;
/// Allowed clock skew for a manifest's `created` timestamp (seconds).
pub const UPDATE_CLOCK_SKEW_SECS: u64 = 5 * 60;

/// One platform artifact inside a signed manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateArtifact {
    /// Rust target triple, e.g. `x86_64-unknown-linux-gnu`.
    pub target: String,
    /// Download URL (the worker may also accept a `file://` URI or a local path).
    pub url: String,
    pub size: u64,
    /// Lowercase or uppercase hex SHA-256 of the artifact.
    pub sha256: String,
}

/// Signed update manifest (`manifest.json`). The signature lives in `manifest.json.sig`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateManifest {
    pub version: String,
    pub channel: String,
    pub created: u64,
    pub expires: u64,
    #[serde(default)]
    pub min_from: Option<String>,
    #[serde(default)]
    pub allow_downgrade: bool,
    #[serde(default)]
    pub artifacts: Vec<UpdateArtifact>,
}

impl UpdateManifest {
    /// Parses manifest bytes; the caller must pass the same bytes that were signed.
    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        if bytes.len() > UPDATE_MANIFEST_MAX_BYTES {
            bail!(
                "update manifest is too large ({} bytes; max {UPDATE_MANIFEST_MAX_BYTES})",
                bytes.len()
            );
        }
        let manifest: Self =
            serde_json::from_slice(bytes).context("invalid update manifest JSON")?;
        manifest.validate_shape()?;
        Ok(manifest)
    }

    fn validate_shape(&self) -> anyhow::Result<()> {
        if self.version.trim().is_empty() {
            bail!("update manifest has an empty version");
        }
        if parse_version(&self.version).is_none() {
            bail!(
                "update manifest version `{}` is not a valid version",
                self.version
            );
        }
        if self.expires != 0 && self.expires < self.created {
            bail!("update manifest expires before it was created");
        }
        if self.artifacts.len() > 64 {
            bail!("update manifest has too many artifacts");
        }
        for artifact in &self.artifacts {
            if artifact.target.trim().is_empty() {
                bail!("update artifact has an empty target");
            }
            if artifact.sha256.len() != 64
                || !artifact.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            {
                bail!(
                    "update artifact for `{}` has an invalid SHA-256",
                    artifact.target
                );
            }
        }
        Ok(())
    }

    /// Returns the artifact for `target` after verifying signature, freshness, version rules
    /// and artifact metadata.
    pub fn verify(
        &self,
        signed_bytes: &[u8],
        signature: &str,
        pubkeys: &[[u8; 32]],
        current_version: &str,
        target: &str,
        now_unix: u64,
    ) -> anyhow::Result<UpdateArtifact> {
        verify_manifest_signature(signed_bytes, signature, pubkeys)?;
        self.check_policy(current_version, now_unix)?;
        let normalized = target.trim();
        self.artifacts
            .iter()
            .find(|a| a.target == normalized)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!("update manifest has no artifact for target `{normalized}`")
            })
    }

    /// Applies expiry, `created`, downgrade and `min_from` checks (signature is separate).
    pub fn check_policy(&self, current_version: &str, now_unix: u64) -> anyhow::Result<()> {
        if self.expires != 0 && now_unix > self.expires {
            bail!(
                "update manifest expired at {} (now {now_unix})",
                self.expires
            );
        }
        if self.created > now_unix.saturating_add(UPDATE_CLOCK_SKEW_SECS) {
            bail!(
                "update manifest was created in the future ({})",
                self.created
            );
        }
        let current = parse_version(current_version)
            .ok_or_else(|| anyhow::anyhow!("current version `{current_version}` is invalid"))?;
        let offered = parse_version(&self.version)
            .ok_or_else(|| anyhow::anyhow!("manifest version `{}` is invalid", self.version))?;
        match offered.cmp(&current) {
            Ordering::Less if !self.allow_downgrade => {
                bail!(
                    "refusing downgrade from {current_version} to {} (allow_downgrade is false)",
                    self.version
                );
            }
            Ordering::Equal if !self.allow_downgrade => {
                bail!(
                    "update version {} is not newer than the current version {current_version} \
                     (set allow_downgrade to reinstall it)",
                    self.version
                );
            }
            _ => {}
        }
        if let Some(ref min_from) = self.min_from {
            let min = parse_version(min_from).ok_or_else(|| {
                anyhow::anyhow!("manifest min_from `{min_from}` is not a valid version")
            })?;
            if current < min {
                bail!(
                    "cannot update from {current_version}: manifest requires at least {min_from}"
                );
            }
        }
        Ok(())
    }
}

/// Signs exact manifest bytes with an Ed25519 PKCS#8 private key and returns a base64 signature.
pub fn sign_manifest_bytes(pkcs8: &[u8], manifest_bytes: &[u8]) -> anyhow::Result<String> {
    let keypair = Ed25519KeyPair::from_pkcs8(pkcs8)
        .map_err(|_| anyhow::anyhow!("invalid Ed25519 PKCS#8 signing key"))?;
    let signature = keypair.sign(manifest_bytes);
    Ok(crate::fleet::proto::b64_encode(signature.as_ref()))
}

/// Verifies a base64 (or 128-char hex) Ed25519 signature over exact manifest bytes.
pub fn verify_manifest_signature(
    manifest_bytes: &[u8],
    signature: &str,
    pubkeys: &[[u8; 32]],
) -> anyhow::Result<()> {
    let keys: Vec<&[u8; 32]> = pubkeys
        .iter()
        .filter(|k| k.iter().any(|b| *b != 0))
        .collect();
    if keys.is_empty() {
        bail!("no update public keys are configured on this worker");
    }
    let sig = decode_signature(signature)
        .ok_or_else(|| anyhow::anyhow!("invalid update signature encoding"))?;
    if sig.len() != 64 {
        bail!(
            "invalid update signature length: expected 64 bytes, got {}",
            sig.len()
        );
    }
    for key in keys {
        if UnparsedPublicKey::new(&ED25519, key)
            .verify(manifest_bytes, &sig)
            .is_ok()
        {
            return Ok(());
        }
    }
    bail!("update manifest signature verification failed")
}

/// Decodes a signature as base64 or as 128 hex characters.
pub fn decode_signature(raw: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim();
    if trimmed.len() == 128 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = Vec::with_capacity(64);
        for pair in trimmed.as_bytes().chunks_exact(2) {
            let s = std::str::from_utf8(pair).ok()?;
            out.push(u8::from_str_radix(s, 16).ok()?);
        }
        return Some(out);
    }
    b64_decode(trimmed)
}

/// Returns only configured (non-zero) compiled-in public keys.
pub fn configured_pubkeys() -> Vec<[u8; 32]> {
    UPDATE_PUBKEYS
        .iter()
        .copied()
        .filter(|k| k.iter().any(|b| *b != 0))
        .collect()
}

/// Checks an artifact's bytes against the signed size and SHA-256.
pub fn verify_artifact_bytes(bytes: &[u8], artifact: &UpdateArtifact) -> anyhow::Result<()> {
    if bytes.len() as u64 != artifact.size {
        bail!(
            "artifact size mismatch: expected {} bytes, got {}",
            artifact.size,
            bytes.len()
        );
    }
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(&artifact.sha256) {
        bail!(
            "artifact SHA-256 mismatch: expected {}, got {actual}",
            artifact.sha256
        );
    }
    Ok(())
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for b in digest.as_ref() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// A parsed dotted version (up to four numeric components plus an optional pre-release tag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    parts: [u64; 4],
    prerelease: Option<String>,
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.parts.cmp(&other.parts) {
            Ordering::Equal => match (&self.prerelease, &other.prerelease) {
                (None, None) => Ordering::Equal,
                // A release outranks any pre-release of the same numbers.
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            },
            ordering => ordering,
        }
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses `1.2.3`, `v1.2`, `0.9.3-rc1`. Returns `None` for anything else.
pub fn parse_version(raw: &str) -> Option<Version> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let (numeric, prerelease) = match trimmed.split_once('-') {
        Some((n, pre)) if !pre.trim().is_empty() => {
            if !pre
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                return None;
            }
            (n, Some(pre.to_string()))
        }
        Some(_) => return None,
        None => (trimmed, None),
    };
    let mut parts = [0u64; 4];
    let mut count = 0usize;
    for piece in numeric.split('.') {
        if count >= parts.len() || piece.is_empty() || !piece.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts[count] = piece.parse().ok()?;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    Some(Version { parts, prerelease })
}

/// Compares two version strings; invalid inputs sort as equal so callers must validate first.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    match (parse_version(a), parse_version(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::KeyPair;

    fn keypair() -> (Vec<u8>, [u8; 32]) {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let mut pubkey = [0u8; 32];
        pubkey.copy_from_slice(pair.public_key().as_ref());
        (pkcs8.as_ref().to_vec(), pubkey)
    }

    fn manifest(now: u64) -> UpdateManifest {
        UpdateManifest {
            version: "0.9.3".into(),
            channel: "stable".into(),
            created: now,
            expires: now + 3600,
            min_from: Some("0.8.0".into()),
            allow_downgrade: false,
            artifacts: vec![UpdateArtifact {
                target: "x86_64-unknown-linux-gnu".into(),
                url: "file:///tmp/worker.new".into(),
                size: 5,
                sha256: sha256_hex(b"hello"),
            }],
        }
    }

    #[test]
    fn sign_verify_and_reject_tampering() {
        let (pkcs8, pubkey) = keypair();
        let now = 1_764_720_000;
        let m = manifest(now);
        let bytes = serde_json::to_vec(&m).unwrap();
        let sig = sign_manifest_bytes(&pkcs8, &bytes).unwrap();

        verify_manifest_signature(&bytes, &sig, &[pubkey]).unwrap();
        let artifact = m
            .verify(
                &bytes,
                &sig,
                &[pubkey],
                "0.9.0",
                "x86_64-unknown-linux-gnu",
                now + 10,
            )
            .unwrap();
        assert_eq!(artifact.size, 5);
        verify_artifact_bytes(b"hello", &artifact).unwrap();
        assert!(verify_artifact_bytes(b"hellx", &artifact).is_err());

        // Any change to the exact signed bytes invalidates the signature.
        let mut tampered = bytes.clone();
        let pos = tampered.iter().position(|b| *b == b'0').unwrap();
        tampered[pos] = b'1';
        assert!(verify_manifest_signature(&tampered, &sig, &[pubkey]).is_err());

        // A different key is rejected.
        let (_other_pkcs8, other_pub) = keypair();
        assert!(verify_manifest_signature(&bytes, &sig, &[other_pub]).is_err());
        // No configured keys is a hard failure.
        assert!(verify_manifest_signature(&bytes, &sig, &[]).is_err());
    }

    #[test]
    fn rejects_expired_downgrade_equal_and_min_from() {
        let (pkcs8, pubkey) = keypair();
        let now = 1_764_720_000;
        let mut m = manifest(now);
        let bytes = serde_json::to_vec(&m).unwrap();
        let sig = sign_manifest_bytes(&pkcs8, &bytes).unwrap();
        let target = "x86_64-unknown-linux-gnu";

        assert!(
            m.verify(&bytes, &sig, &[pubkey], "0.9.0", target, now + 3601)
                .unwrap_err()
                .to_string()
                .contains("expired")
        );

        // Same version is refused unless the signed manifest allows a reinstall.
        assert!(
            m.verify(&bytes, &sig, &[pubkey], "0.9.3", target, now)
                .unwrap_err()
                .to_string()
                .contains("allow_downgrade")
        );
        m.allow_downgrade = true;
        m.verify(&bytes, &sig, &[pubkey], "0.9.3", target, now)
            .unwrap();

        // Older version is refused unless the manifest explicitly allows it.
        m.allow_downgrade = false;
        assert!(
            m.verify(&bytes, &sig, &[pubkey], "1.0.0", target, now)
                .unwrap_err()
                .to_string()
                .contains("downgrade")
        );
        m.allow_downgrade = true;
        m.verify(&bytes, &sig, &[pubkey], "1.0.0", target, now)
            .unwrap();

        // min_from is enforced.
        m.allow_downgrade = false;
        assert!(
            m.verify(&bytes, &sig, &[pubkey], "0.7.9", target, now)
                .unwrap_err()
                .to_string()
                .contains("requires at least")
        );

        // Unknown target is refused.
        assert!(
            m.verify(
                &bytes,
                &sig,
                &[pubkey],
                "0.9.0",
                "aarch64-apple-darwin",
                now
            )
            .unwrap_err()
            .to_string()
            .contains("no artifact")
        );
    }

    #[test]
    fn future_created_and_bad_shape_are_rejected() {
        let now = 1_764_720_000;
        let mut m = manifest(now + 3600);
        assert!(
            m.check_policy("0.9.0", now)
                .unwrap_err()
                .to_string()
                .contains("future")
        );
        m.created = now;
        m.artifacts[0].sha256 = "xyz".into();
        assert!(m.validate_shape().is_err());
        m.artifacts[0].sha256 = sha256_hex(b"hello");
        m.version = "not-a-version".into();
        assert!(m.validate_shape().is_err());
    }

    #[test]
    fn version_ordering_handles_prefixes_and_prereleases() {
        assert_eq!(compare_versions("0.9.3", "0.9.2"), Ordering::Greater);
        assert_eq!(compare_versions("v1.2.0", "1.1.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0.0-rc1", "1.0.0"), Ordering::Less);
        assert_eq!(compare_versions("2.0.0", "10.0.0"), Ordering::Less);
        assert!(parse_version("1..2").is_none());
        assert!(parse_version("1.2-beta!").is_none());
    }

    #[test]
    fn hex_signature_encoding_is_accepted() {
        let (pkcs8, pubkey) = keypair();
        let bytes = serde_json::to_vec(&manifest(1_764_720_000)).unwrap();
        let b64 = sign_manifest_bytes(&pkcs8, &bytes).unwrap();
        let raw = decode_signature(&b64).unwrap();
        let mut hex = String::with_capacity(128);
        for b in &raw {
            let _ = write!(hex, "{b:02x}");
        }
        verify_manifest_signature(&bytes, &hex, &[pubkey]).unwrap();
    }
}
