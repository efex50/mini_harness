use super::*;

/// CLI-provided shared secrets shorter than this are flagged as weak at startup (G8).
pub const MIN_RECOMMENDED_SECRET_LEN: usize = 32;

/// Warns (never logs the secret itself) when a CLI-provided shared secret looks weak.
/// Called when the server builds its token store / admin credentials (G8).
pub fn warn_if_weak_secret(label: &str, secret: &str) {
    if let Some(warning) = weak_secret_warning(label, secret) {
        eprintln!("{warning}");
    }
}

/// Warning for a secret shorter than [`MIN_RECOMMENDED_SECRET_LEN`] characters or with very
/// little character diversity. Never contains the secret.
pub(super) fn weak_secret_warning(label: &str, secret: &str) -> Option<String> {
    let len = secret.trim().chars().count();
    let distinct = secret
        .trim()
        .chars()
        .collect::<std::collections::HashSet<_>>()
        .len();
    let weak = len < MIN_RECOMMENDED_SECRET_LEN || distinct < 8;
    weak.then(|| {
        format!(
            "[security] warning: {label} looks weak (length {len}, {distinct} distinct characters; \
             recommend >= {MIN_RECOMMENDED_SECRET_LEN} random characters). \
             The value itself is not logged."
        )
    })
}

pub(super) fn record_to_view(rec: &TokenRecord) -> TokenView {
    record_to_view_at(rec, now_secs())
}

pub(super) fn effective_status(status: TokenStatus, expired: bool, exhausted: bool) -> String {
    match status {
        TokenStatus::Active if expired => "expired".to_string(),
        TokenStatus::Active if exhausted => "exhausted".to_string(),
        other => other.to_string(),
    }
}

pub(super) fn record_to_view_at(rec: &TokenRecord, now: u64) -> TokenView {
    TokenView {
        id: rec.id.clone(),
        name: rec.name.clone(),
        role: rec.role,
        status: rec.status,
        effective_status: effective_status(
            rec.status,
            rec.expires_at.is_some_and(|e| now >= e),
            rec.max_uses.is_some_and(|m| rec.uses_count >= m),
        ),
        source: TokenSource::Managed,
        created_at: rec.created_at,
        last_used_at: rec.last_used_at,
        last_used_peer: rec.last_used_peer.clone(),
        active_connections: 0,
        connected_ids: Vec::new(),
        expires_at: rec.expires_at,
        expired: rec.expires_at.is_some_and(|e| now >= e),
        expiring_soon: rec.status == TokenStatus::Active
            && rec
                .expires_at
                .is_some_and(|e| now < e && e - now <= EXPIRING_SOON_SECS),
        scope: rec.scope.clone(),
        admin_level: rec.admin_level,
        enroll: rec.enroll,
        bound_worker: rec.bound_worker.clone(),
        max_uses: rec.max_uses,
        uses_count: rec.uses_count,
        remaining_uses: rec.max_uses.map(|m| m.saturating_sub(rec.uses_count)),
        exhausted: rec.max_uses.is_some_and(|m| rec.uses_count >= m),
        debug_unlimited: rec.debug_unlimited,
        activation: rec.activation,
        allowed_tags: rec.allowed_tags.clone(),
        reactivate_worker_id: rec.reactivate_worker_id.clone(),
    }
}

pub(super) fn validate_token_name(name: &str) -> anyhow::Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        bail!("token name must be 1..=64 characters");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
    {
        bail!("token name may only contain [A-Za-z0-9 ._-]");
    }
    Ok(trimmed.to_string())
}

pub(super) fn parse_managed_token(raw: &str) -> Option<(&str, &str)> {
    let rest = raw.strip_prefix("mht_")?;
    let (id, secret_hex) = rest.rsplit_once('_')?;
    let id_hex = id.strip_prefix("tk_")?;
    if id_hex.len() != 8
        || !id_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    if secret_hex.len() != 64
        || !secret_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some((id, secret_hex))
}

pub(super) fn sha256_hex(data: &[u8]) -> String {
    let d = digest(&SHA256, data);
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
