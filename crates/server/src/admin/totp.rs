//! Step-up TOTP 2FA (RFC 6238 HMAC-SHA1) with replay protection and single-use recovery codes.
//!
//! Pure Rust implementation backed by `ring` (zero additional external crates).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;

use ring::digest::{SHA256, digest};
use ring::hmac::{HMAC_SHA1_FOR_LEGACY_USE_ONLY, Key, sign};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::fleet::proto::constant_time_eq;
use crate::fleet::store_util;

/// Time step period in seconds (RFC 6238 default).
pub const TOTP_PERIOD_SECS: u64 = 30;
/// Secret size in bytes (160-bit per RFC 6238 / RFC 4226).
pub const TOTP_SECRET_BYTES: usize = 20;
/// Pending enrollment lifetime before confirmation (10 minutes).
pub const PENDING_TTL_SECS: u64 = 10 * 60;
/// Maximum simultaneous pending enrollments in memory.
const MAX_PENDING: usize = 1024;
/// Number of single-use recovery codes generated on confirmation.
pub const RECOVERY_CODE_COUNT: usize = 8;
/// Length of each alphanumeric recovery code.
pub const RECOVERY_CODE_LEN: usize = 12;

/// Unambiguous 32-char alphanumeric alphabet (no 0/O/1/I) so `byte & 31` has zero modulo bias.
const RECOVERY_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Standard RFC 4648 Base32 alphabet.
const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// Persistent TOTP enrollment record stored per subject (`token_id`) in `totp.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TotpRecord {
    pub secret_b32: String,
    pub created_at: u64,
    #[serde(default)]
    pub last_used_step: Option<u64>,
    #[serde(default)]
    pub recovery_hashes: Vec<String>,
}

/// Public status summary for `GET /api/totp/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TotpStatus {
    pub enrolled: bool,
    pub created_at: Option<u64>,
    pub recovery_remaining: usize,
}

/// Returned by `POST /api/totp/enroll` for QR / authenticator setup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TotpEnrollChallenge {
    pub secret_b32: String,
    pub otpauth_uri: String,
}

/// Errors produced by TOTP enrollment/confirmation/disable operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TotpError {
    AlreadyEnrolled,
    NotEnrolled,
    NoPendingEnrollment,
    InvalidCode,
    MissingCode,
    Internal(String),
}

impl std::fmt::Display for TotpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyEnrolled => write!(f, "TOTP is already enrolled"),
            Self::NotEnrolled => write!(f, "TOTP is not enrolled"),
            Self::NoPendingEnrollment => {
                write!(
                    f,
                    "no pending TOTP enrollment (start /api/totp/enroll first)"
                )
            }
            Self::InvalidCode => write!(f, "invalid or replayed TOTP code"),
            Self::MissingCode => write!(f, "TOTP code or recovery code is required"),
            Self::Internal(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Debug, Clone)]
struct PendingTotp {
    secret_b32: String,
    created_at: u64,
}

/// Encodes `data` into unpadded uppercase RFC 4648 Base32.
pub fn base32_encode(data: &[u8]) -> String {
    if data.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity((data.len() * 8).div_ceil(5));
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in data {
        buf = (buf << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((buf >> bits) & 0x1f) as usize;
            out.push(BASE32_ALPHABET[idx] as char);
        }
    }
    if bits > 0 {
        let idx = ((buf << (5 - bits)) & 0x1f) as usize;
        out.push(BASE32_ALPHABET[idx] as char);
    }
    out
}

/// Decodes RFC 4648 Base32 (case-insensitive; strips ASCII spaces, `-`, and `=`).
pub fn base32_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 5 / 8);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'-' | b'=') {
            continue;
        }
        let val = match b.to_ascii_uppercase() {
            c @ b'A'..=b'Z' => c - b'A',
            c @ b'2'..=b'7' => (c - b'2') + 26,
            _ => return Err("invalid Base32 character".to_string()),
        };
        buf = (buf << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    // Reject non-zero trailing bits if any.
    if bits > 0 && (buf & ((1u32 << bits) - 1)) != 0 {
        return Err("invalid Base32 trailing bits".to_string());
    }
    Ok(out)
}

/// Computes the 6-digit RFC 6238 HMAC-SHA1 TOTP code for `secret` at counter `step`.
pub fn totp_at_step(secret: &[u8], step: u64) -> String {
    let key = Key::new(HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let msg = step.to_be_bytes();
    let tag = sign(&key, &msg);
    let bytes = tag.as_ref();
    let offset = (bytes[bytes.len() - 1] & 0x0f) as usize;
    let binary = u32::from_be_bytes([
        bytes[offset] & 0x7f,
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ]);
    let otp = binary % 1_000_000;
    format!("{otp:06}")
}

/// Computes the 6-digit TOTP code for `secret` at unix timestamp `now_unix`.
pub fn totp_at_time(secret: &[u8], now_unix: u64) -> String {
    totp_at_step(secret, now_unix / TOTP_PERIOD_SECS)
}

/// Normalizes a user-supplied 6-digit TOTP code (strips spaces/hyphens).
fn normalize_totp_code(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if cleaned.len() == 6 && cleaned.bytes().all(|b| b.is_ascii_digit()) {
        Some(cleaned)
    } else {
        None
    }
}

/// Evaluates offsets `[-1, 0, +1]` around `now_unix / 30` in constant time (no early return)
/// and returns the matching step if any candidate matched.
pub fn verify_totp_window(secret: &[u8], candidate: &str, now_unix: u64) -> Option<u64> {
    let clean = normalize_totp_code(candidate)?;
    let base_step = now_unix / TOTP_PERIOD_SECS;
    let mut matched: Option<u64> = None;
    for delta in [-1i64, 0i64, 1i64] {
        // Compute a valid step for every iteration so all 3 HMACs always execute.
        let (step, valid_step) = match base_step.checked_add_signed(delta) {
            Some(s) => (s, true),
            None => (0, false),
        };
        let expected = totp_at_step(secret, step);
        let eq = constant_time_eq(expected.as_bytes(), clean.as_bytes());
        if valid_step && eq {
            matched = Some(step);
        }
    }
    matched
}

fn normalize_recovery_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn sha256_hex(data: &[u8]) -> String {
    let d = digest(&SHA256, data);
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn generate_recovery_codes() -> Result<(Vec<String>, Vec<String>), TotpError> {
    let rng = SystemRandom::new();
    let mut codes = Vec::with_capacity(RECOVERY_CODE_COUNT);
    let mut hashes = Vec::with_capacity(RECOVERY_CODE_COUNT);
    for _ in 0..RECOVERY_CODE_COUNT {
        let mut buf = [0u8; RECOVERY_CODE_LEN];
        rng.fill(&mut buf)
            .map_err(|_| TotpError::Internal("CSPRNG failed".to_string()))?;
        let code: String = buf
            .iter()
            .map(|b| RECOVERY_ALPHABET[(b & 31) as usize] as char)
            .collect();
        hashes.push(sha256_hex(code.as_bytes()));
        codes.push(code);
    }
    Ok((codes, hashes))
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Builds an `otpauth://totp/...` URI compatible with standard authenticator apps.
pub fn build_otpauth_uri(issuer: &str, account: &str, secret_b32: &str) -> String {
    let enc_issuer = url_encode_component(issuer);
    let enc_account = url_encode_component(account);
    format!(
        "otpauth://totp/{enc_issuer}:{enc_account}?secret={secret_b32}&issuer={enc_issuer}&algorithm=SHA1&digits=6&period={TOTP_PERIOD_SECS}"
    )
}

/// Persistent TOTP enrollment store (`<data>/totp.json`) + in-memory pending challenges.
pub struct TotpStore {
    path: Option<PathBuf>,
    records: Mutex<BTreeMap<String, TotpRecord>>,
    pending: Mutex<HashMap<String, PendingTotp>>,
}

impl TotpStore {
    /// Opens `<data>/totp.json` (or memory-only when `path` is `None`).
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let records: BTreeMap<String, TotpRecord> = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            records: Mutex::new(records),
            pending: Mutex::new(HashMap::new()),
        })
    }

    pub fn is_enrolled(&self, subject: &str) -> bool {
        self.records
            .lock()
            .expect("totp records lock poisoned")
            .contains_key(subject)
    }

    pub fn status(&self, subject: &str) -> TotpStatus {
        let records = self.records.lock().expect("totp records lock poisoned");
        match records.get(subject) {
            Some(rec) => TotpStatus {
                enrolled: true,
                created_at: Some(rec.created_at),
                recovery_remaining: rec.recovery_hashes.len(),
            },
            None => TotpStatus {
                enrolled: false,
                created_at: None,
                recovery_remaining: 0,
            },
        }
    }

    /// Starts an unconfirmed TOTP enrollment in memory (not written to `totp.json`).
    pub fn start_enroll(
        &self,
        subject: &str,
        account_label: &str,
        now_unix: u64,
    ) -> Result<TotpEnrollChallenge, TotpError> {
        if self.is_enrolled(subject) {
            return Err(TotpError::AlreadyEnrolled);
        }
        let mut raw_secret = [0u8; TOTP_SECRET_BYTES];
        SystemRandom::new()
            .fill(&mut raw_secret)
            .map_err(|_| TotpError::Internal("CSPRNG failed".to_string()))?;
        let secret_b32 = base32_encode(&raw_secret);
        let label = if account_label.trim().is_empty() {
            subject
        } else {
            account_label.trim()
        };
        let otpauth_uri = build_otpauth_uri("mini_harness", label, &secret_b32);

        let mut pending = self.pending.lock().expect("totp pending lock poisoned");
        pending.retain(|_, p| now_unix < p.created_at.saturating_add(PENDING_TTL_SECS));
        if pending.len() >= MAX_PENDING
            && !pending.contains_key(subject)
            && let Some(oldest) = pending
                .iter()
                .min_by_key(|(_, p)| p.created_at)
                .map(|(k, _)| k.clone())
        {
            pending.remove(&oldest);
        }
        pending.insert(
            subject.to_string(),
            PendingTotp {
                secret_b32: secret_b32.clone(),
                created_at: now_unix,
            },
        );
        Ok(TotpEnrollChallenge {
            secret_b32,
            otpauth_uri,
        })
    }

    /// Confirms a pending TOTP enrollment, persists `TotpRecord` to `totp.json`, and returns
    /// the 8 plaintext single-use recovery codes once.
    pub fn confirm_enroll(
        &self,
        subject: &str,
        code: &str,
        now_unix: u64,
    ) -> Result<Vec<String>, TotpError> {
        // Hold records lock across check + write so concurrent confirms cannot race.
        let mut records = self.records.lock().expect("totp records lock poisoned");
        if records.contains_key(subject) {
            return Err(TotpError::AlreadyEnrolled);
        }
        let pending_entry = {
            let mut pending = self.pending.lock().expect("totp pending lock poisoned");
            pending.retain(|_, p| now_unix < p.created_at.saturating_add(PENDING_TTL_SECS));
            pending.get(subject).cloned()
        };
        let Some(pending_entry) = pending_entry else {
            return Err(TotpError::NoPendingEnrollment);
        };
        let secret = base32_decode(&pending_entry.secret_b32).map_err(TotpError::Internal)?;
        let Some(matched_step) = verify_totp_window(&secret, code, now_unix) else {
            return Err(TotpError::InvalidCode);
        };
        let (recovery_codes, recovery_hashes) = generate_recovery_codes()?;
        let record = TotpRecord {
            secret_b32: pending_entry.secret_b32,
            created_at: now_unix,
            last_used_step: Some(matched_step),
            recovery_hashes,
        };
        records.insert(subject.to_string(), record);
        if let Err(err) = store_util::save(self.path.as_deref(), &*records) {
            records.remove(subject);
            return Err(TotpError::Internal(format!(
                "failed to persist totp.json: {err:#}"
            )));
        }
        self.pending
            .lock()
            .expect("totp pending lock poisoned")
            .remove(subject);
        Ok(recovery_codes)
    }

    /// Verifies a TOTP code for `subject` with replay protection (`matched_step > prev`)
    /// and flushes `last_used_step` to `totp.json` immediately on success.
    pub fn verify_code(&self, subject: &str, code: &str, now_unix: u64) -> bool {
        let mut records = self.records.lock().expect("totp records lock poisoned");
        let Some(rec) = records.get_mut(subject) else {
            return false;
        };
        let Ok(secret) = base32_decode(&rec.secret_b32) else {
            return false;
        };
        let Some(matched_step) = verify_totp_window(&secret, code, now_unix) else {
            return false;
        };
        if let Some(prev) = rec.last_used_step
            && matched_step <= prev
        {
            return false;
        }
        rec.last_used_step = Some(matched_step);
        store_util::save_logged(self.path.as_deref(), &*records);
        true
    }

    /// Verifies and consumes one single-use recovery code for `subject`, flushing immediately.
    pub fn verify_recovery_code(&self, subject: &str, recovery_code: &str) -> bool {
        let normalized = normalize_recovery_code(recovery_code);
        if normalized.is_empty() {
            return false;
        }
        let target_hash = sha256_hex(normalized.as_bytes());
        let mut records = self.records.lock().expect("totp records lock poisoned");
        let Some(rec) = records.get_mut(subject) else {
            return false;
        };
        // Constant-time scan across all stored recovery hashes without early return.
        let mut matched_idx: Option<usize> = None;
        for (i, stored) in rec.recovery_hashes.iter().enumerate() {
            if constant_time_eq(stored.as_bytes(), target_hash.as_bytes()) {
                matched_idx = Some(i);
            }
        }
        if let Some(idx) = matched_idx {
            rec.recovery_hashes.remove(idx);
            store_util::save_logged(self.path.as_deref(), &*records);
            true
        } else {
            false
        }
    }

    /// Verifies either a TOTP code or a single-use recovery code.
    pub fn verify_code_or_recovery(
        &self,
        subject: &str,
        totp_code: Option<&str>,
        recovery_code: Option<&str>,
        now_unix: u64,
    ) -> bool {
        if let Some(code) = totp_code.map(str::trim).filter(|s| !s.is_empty()) {
            return self.verify_code(subject, code, now_unix);
        }
        if let Some(rc) = recovery_code.map(str::trim).filter(|s| !s.is_empty()) {
            return self.verify_recovery_code(subject, rc);
        }
        false
    }

    /// Disables TOTP for `subject` after verifying a valid TOTP code or recovery code.
    pub fn disable(
        &self,
        subject: &str,
        totp_code: Option<&str>,
        recovery_code: Option<&str>,
        now_unix: u64,
    ) -> Result<(), TotpError> {
        let totp_clean = totp_code.map(str::trim).filter(|s| !s.is_empty());
        let rec_clean = recovery_code.map(str::trim).filter(|s| !s.is_empty());
        if totp_clean.is_none() && rec_clean.is_none() {
            return Err(TotpError::MissingCode);
        }
        if !self.is_enrolled(subject) {
            return Err(TotpError::NotEnrolled);
        }
        if !self.verify_code_or_recovery(subject, totp_clean, rec_clean, now_unix) {
            return Err(TotpError::InvalidCode);
        }
        let mut records = self.records.lock().expect("totp records lock poisoned");
        records.remove(subject);
        store_util::save(self.path.as_deref(), &*records)
            .map_err(|e| TotpError::Internal(format!("failed to persist totp.json: {e:#}")))?;
        self.pending
            .lock()
            .expect("totp pending lock poisoned")
            .remove(subject);
        Ok(())
    }

    /// Administrative reset: removes `subject` from `totp.json` and pending enrollments.
    /// Returns `true` if an enrolled record existed and was removed.
    pub fn admin_reset(&self, subject: &str) -> anyhow::Result<bool> {
        let mut records = self.records.lock().expect("totp records lock poisoned");
        let existed = records.remove(subject).is_some();
        if existed {
            store_util::save(self.path.as_deref(), &*records)?;
        }
        self.pending
            .lock()
            .expect("totp pending lock poisoned")
            .remove(subject);
        Ok(existed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_rfc4648_vectors_and_normalization() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "MY"),
            (b"fo", "MZXQ"),
            (b"foo", "MZXW6"),
            (b"foob", "MZXW6YQ"),
            (b"fooba", "MZXW6YTB"),
            (b"foobar", "MZXW6YTBOI"),
            (b"12345678901234567890", "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"),
        ];
        for &(raw, b32) in cases {
            assert_eq!(base32_encode(raw), b32);
            assert_eq!(base32_decode(b32).unwrap(), raw);
        }
        // Case-insensitive + strips spaces, hyphens, and '=' padding.
        assert_eq!(base32_decode("my======").unwrap(), b"f");
        assert_eq!(
            base32_decode("gezd-gnbv gy3t qojq==").unwrap(),
            b"1234567890"
        );
        // Invalid characters rejected.
        assert!(base32_decode("INVALID0189").is_err());
    }

    #[test]
    fn rfc6238_sha1_test_vectors() {
        // RFC 6238 Appendix B SHA-1 test vectors (20-byte ASCII secret), 6-digit truncation.
        let secret = b"12345678901234567890";
        let vectors = [
            (59u64, "287082"),
            (1_111_111_109, "081804"),
            (1_111_111_111, "050471"),
            (1_234_567_890, "005924"),
            (2_000_000_000, "279037"),
            (20_000_000_000, "353130"),
        ];
        for (ts, expected) in vectors {
            assert_eq!(totp_at_time(secret, ts), expected, "ts={ts}");
        }
    }

    #[test]
    fn skew_window_accepts_minus_one_zero_plus_one_and_rejects_plus_two() {
        let secret = b"12345678901234567890";
        let base_ts = 1_700_000_010u64; // step = 56666667
        let base_step = base_ts / 30;
        let code_prev = totp_at_step(secret, base_step - 1);
        let code_curr = totp_at_step(secret, base_step);
        let code_next = totp_at_step(secret, base_step + 1);
        let code_too_old = totp_at_step(secret, base_step - 2);
        let code_too_new = totp_at_step(secret, base_step + 2);

        assert_eq!(
            verify_totp_window(secret, &code_prev, base_ts),
            Some(base_step - 1)
        );
        assert_eq!(
            verify_totp_window(secret, &code_curr, base_ts),
            Some(base_step)
        );
        assert_eq!(
            verify_totp_window(secret, &code_next, base_ts),
            Some(base_step + 1)
        );
        assert_eq!(verify_totp_window(secret, &code_too_old, base_ts), None);
        assert_eq!(verify_totp_window(secret, &code_too_new, base_ts), None);
    }

    #[test]
    fn enrollment_replay_protection_recovery_codes_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("totp.json");
        let store = TotpStore::open(Some(path.clone())).unwrap();
        let subject = "cli:admin";
        let t0 = 1_700_000_000u64;

        // Pending enrollment is NOT persisted until confirmed.
        let challenge = store.start_enroll(subject, "CLI admin", t0).unwrap();
        assert!(
            challenge
                .otpauth_uri
                .starts_with("otpauth://totp/mini_harness:")
        );
        assert!(challenge.otpauth_uri.contains(&challenge.secret_b32));
        assert!(!store.is_enrolled(subject));
        assert!(!path.exists());

        // Wrong code fails confirmation and does not persist.
        assert_eq!(
            store.confirm_enroll(subject, "000000", t0),
            Err(TotpError::InvalidCode)
        );
        assert!(!path.exists());

        // Valid code confirms and returns 8 unique 12-char alphanumeric recovery codes.
        let secret = base32_decode(&challenge.secret_b32).unwrap();
        let code0 = totp_at_time(&secret, t0);
        let recovery_codes = store.confirm_enroll(subject, &code0, t0).unwrap();
        assert_eq!(recovery_codes.len(), RECOVERY_CODE_COUNT);
        for rc in &recovery_codes {
            assert_eq!(rc.len(), RECOVERY_CODE_LEN);
            assert!(rc.bytes().all(|b| b.is_ascii_alphanumeric()));
        }
        assert!(store.is_enrolled(subject));
        assert!(path.exists());

        // File must not contain plaintext recovery codes, and must be 0600 on Unix.
        let raw_file = std::fs::read_to_string(&path).unwrap();
        for rc in &recovery_codes {
            assert!(!raw_file.contains(rc), "plaintext recovery code persisted!");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Cannot re-enroll while already enrolled.
        assert_eq!(
            store.start_enroll(subject, "CLI admin", t0 + 1),
            Err(TotpError::AlreadyEnrolled)
        );

        // Replay of the confirmation code (same step) is rejected!
        assert!(!store.verify_code(subject, &code0, t0 + 5));

        // Next step (+30s) succeeds, and immediate replay of that step is rejected.
        let t1 = t0 + 30;
        let code1 = totp_at_time(&secret, t1);
        assert!(store.verify_code(subject, &code1, t1));
        assert!(!store.verify_code(subject, &code1, t1 + 1));

        // Reopen from disk: last_used_step was flushed so replay is STILL rejected.
        let reopened = TotpStore::open(Some(path.clone())).unwrap();
        assert!(reopened.is_enrolled(subject));
        assert!(!reopened.verify_code(subject, &code1, t1 + 2));

        // Recovery code works once (case-insensitive / hyphen tolerant) and is consumed.
        let rc0 = &recovery_codes[0];
        let dashed = format!("{}-{}", &rc0[..6].to_lowercase(), &rc0[6..]);
        assert!(reopened.verify_recovery_code(subject, &dashed));
        assert_eq!(
            reopened.status(subject).recovery_remaining,
            RECOVERY_CODE_COUNT - 1
        );
        // Second use of the same recovery code fails.
        assert!(!reopened.verify_recovery_code(subject, rc0));

        // Disable with another recovery code removes record.
        reopened
            .disable(subject, None, Some(&recovery_codes[1]), t1 + 60)
            .unwrap();
        assert!(!reopened.is_enrolled(subject));

        // Re-enroll & test admin_reset.
        let ch2 = reopened
            .start_enroll("oidc:user1", "alice@ex.com", t1 + 100)
            .unwrap();
        let sec2 = base32_decode(&ch2.secret_b32).unwrap();
        let c2 = totp_at_time(&sec2, t1 + 100);
        reopened
            .confirm_enroll("oidc:user1", &c2, t1 + 100)
            .unwrap();
        assert!(reopened.admin_reset("oidc:user1").unwrap());
        assert!(!reopened.admin_reset("oidc:user1").unwrap());
        assert!(!reopened.is_enrolled("oidc:user1"));
    }

    #[test]
    fn pending_enrollment_expires_after_ttl() {
        let store = TotpStore::open(None).unwrap();
        let t0 = 1_700_000_000u64;
        let ch = store.start_enroll("cli:admin", "admin", t0).unwrap();
        let sec = base32_decode(&ch.secret_b32).unwrap();
        let later = t0 + PENDING_TTL_SECS;
        let code = totp_at_time(&sec, later);
        assert_eq!(
            store.confirm_enroll("cli:admin", &code, later),
            Err(TotpError::NoPendingEnrollment)
        );
    }
}
