use super::*;

impl TokenStore {
    /// Atomically binds a one-time enrollment token to `worker_id` and clears its expiry.
    ///
    /// Re-binding to the *same* `worker_id` succeeds; binding to a different `worker_id` fails
    /// with [`BindError::AlreadyBound`].
    pub fn bind_enrollment(&self, token_id: &str, worker_id: &str) -> Result<(), BindError> {
        self.bind_enrollment_at(token_id, worker_id, now_secs())
            .map(|_| ())
    }

    /// Like [`Self::bind_enrollment`], returning whether this call performed the initial bind.
    pub fn bind_enrollment_checked(
        &self,
        token_id: &str,
        worker_id: &str,
    ) -> Result<BindOutcome, BindError> {
        self.bind_enrollment_at(token_id, worker_id, now_secs())
    }

    /// Like [`Self::bind_enrollment_checked`] with an explicit clock (unix seconds), for tests.
    pub fn bind_enrollment_at(
        &self,
        token_id: &str,
        worker_id: &str,
        now: u64,
    ) -> Result<BindOutcome, BindError> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let prev_expires_at = {
            let rec = inner.records.get_mut(token_id).ok_or(BindError::NotFound)?;
            if !rec.enroll {
                return Err(BindError::NotEnrollmentToken);
            }
            if rec.status != TokenStatus::Active {
                return Err(BindError::Inactive);
            }
            if let Some(ref existing) = rec.bound_worker {
                return if existing == worker_id {
                    Ok(BindOutcome::AlreadyBound)
                } else {
                    Err(BindError::AlreadyBound {
                        bound_worker: existing.clone(),
                    })
                };
            }
            if rec.expires_at.is_some_and(|e| now >= e) {
                return Err(BindError::Expired);
            }
            let prev = rec.expires_at;
            rec.bound_worker = Some(worker_id.to_string());
            rec.expires_at = None;
            prev
        };
        if let Err(err) = inner.save_to_disk() {
            if let Some(rec) = inner.records.get_mut(token_id) {
                rec.bound_worker = None;
                rec.expires_at = prev_expires_at;
            }
            return Err(BindError::PersistenceFailed(format!("{err:#}")));
        }
        Ok(BindOutcome::NewlyBound)
    }

    /// Creates a new G13 worker activation (or reactivation) token with bounded TTL and uses
    /// (unless `debug_unlimited == true` for a non-reactivation token).
    pub fn create_activation(
        &self,
        name: &str,
        opts: ActivationTokenOpts,
    ) -> anyhow::Result<CreatedToken> {
        self.create_activation_at(name, opts, now_secs())
    }

    /// Like [`Self::create_activation`] with an explicit clock (unix seconds), for tests.
    pub fn create_activation_at(
        &self,
        name: &str,
        opts: ActivationTokenOpts,
        now: u64,
    ) -> anyhow::Result<CreatedToken> {
        let valid_name = validate_token_name(name)?;
        let allowed_tags = crate::fleet::inventory::normalize_tags(&opts.allowed_tags)?;

        if let Some(ref wid) = opts.reactivate_worker_id {
            crate::fleet::proto::validate_worker_id(wid)
                .with_context(|| format!("invalid reactivate_worker_id `{wid}`"))?;
            if opts.debug_unlimited {
                bail!("reactivation tokens cannot have debug_unlimited=true");
            }
            match opts.max_uses {
                Some(0) => bail!("max_uses must be at least 1"),
                Some(1) | None => {}
                Some(_) => bail!("reactivation tokens must have max_uses=1"),
            }
            let Some(ttl) = opts.ttl_secs else {
                bail!("reactivation tokens require a finite ttl_secs (never unlimited)");
            };
            if !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl) {
                bail!("ttl_secs must be between {MIN_TOKEN_TTL_SECS} and {MAX_TOKEN_TTL_SECS}");
            }
        } else {
            if opts.max_uses == Some(0) {
                bail!(
                    "max_uses must be at least 1 (or omitted with debug_unlimited=true for unlimited)"
                );
            }
            if (opts.ttl_secs.is_none() || opts.max_uses.is_none()) && !opts.debug_unlimited {
                bail!(
                    "unlimited activation tokens (no expiry or unlimited uses) require debug_unlimited=true"
                );
            }
            if let Some(ttl) = opts.ttl_secs
                && !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl)
            {
                bail!("ttl_secs must be between {MIN_TOKEN_TTL_SECS} and {MAX_TOKEN_TTL_SECS}");
            }
        }

        let effective_max_uses = if opts.reactivate_worker_id.is_some() {
            Some(1)
        } else {
            opts.max_uses
        };
        let enroll = opts.enroll_compat
            && effective_max_uses == Some(1)
            && opts.reactivate_worker_id.is_none();

        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let mut id = format!("tk_{}", random_hex_secure(4)?);
        while inner.records.contains_key(&id) {
            id = format!("tk_{}", random_hex_secure(4)?);
        }
        let secret_hex = random_hex_secure(32)?;
        let secret = format!("mht_{id}_{secret_hex}");
        let secret_hash = sha256_hex(secret_hex.as_bytes());
        let record = TokenRecord {
            id: id.clone(),
            name: valid_name,
            role: Role::Worker,
            status: TokenStatus::Active,
            secret_hash,
            created_at: now,
            last_used_at: None,
            last_used_peer: None,
            expires_at: opts.ttl_secs.map(|t| now.saturating_add(t)),
            scope: None,
            admin_level: None,
            enroll,
            bound_worker: None,
            max_uses: effective_max_uses,
            uses_count: 0,
            debug_unlimited: opts.debug_unlimited && opts.reactivate_worker_id.is_none(),
            activation: true,
            allowed_tags,
            reactivate_worker_id: opts.reactivate_worker_id,
            require_approval: opts.require_approval,
        };

        let view = record_to_view_at(&record, now);
        inner.records.insert(id.clone(), record);
        if let Err(err) = inner.save_to_disk() {
            inner.records.remove(&id);
            return Err(err);
        }

        Ok(CreatedToken { view, secret })
    }

    /// Creates an unlimited debug worker activation token (`ttl=None, max_uses=None, debug_unlimited=true`).
    pub fn create_debug_token(
        &self,
        name: &str,
        allowed_tags: Vec<String>,
    ) -> anyhow::Result<CreatedToken> {
        self.create_debug_token_with_at(name, allowed_tags, now_secs())
    }

    /// Like [`Self::create_debug_token`] with an explicit clock (unix seconds), for tests.
    pub fn create_debug_token_with_at(
        &self,
        name: &str,
        allowed_tags: Vec<String>,
        now: u64,
    ) -> anyhow::Result<CreatedToken> {
        self.create_activation_at(
            name,
            ActivationTokenOpts {
                ttl_secs: None,
                max_uses: None,
                debug_unlimited: true,
                allowed_tags,
                reactivate_worker_id: None,
                require_approval: None,
                enroll_compat: false,
            },
            now,
        )
    }

    /// Marks an existing managed token (any role) as `debug_unlimited = true` and persists.
    pub fn set_debug_unlimited(&self, token_id: &str) -> anyhow::Result<TokenView> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let prev = {
            let rec = inner
                .records
                .get_mut(token_id)
                .ok_or_else(|| anyhow::anyhow!("token `{token_id}` not found"))?;
            if rec.status == TokenStatus::Revoked {
                bail!("token `{token_id}` is revoked (terminal state)");
            }
            if rec.reactivate_worker_id.is_some() {
                bail!("reactivation tokens cannot be marked debug_unlimited");
            }
            let prev = rec.debug_unlimited;
            rec.debug_unlimited = true;
            prev
        };
        if let Err(err) = inner.save_to_disk() {
            if let Some(rec) = inner.records.get_mut(token_id) {
                rec.debug_unlimited = prev;
            }
            return Err(err);
        }
        let rec = inner.records.get(token_id).expect("checked above");
        Ok(record_to_view(rec))
    }

    /// Verifies a presented worker activation token without incrementing `uses_count`.
    pub fn verify_activation_token(
        &self,
        presented: &str,
    ) -> Result<ActivationTokenInfo, ActivationError> {
        self.verify_activation_token_at(presented, now_secs())
    }

    /// Like [`Self::verify_activation_token`] with an explicit clock (unix seconds), for tests.
    pub fn verify_activation_token_at(
        &self,
        presented: &str,
        now: u64,
    ) -> Result<ActivationTokenInfo, ActivationError> {
        let Some((id, secret_hex)) = parse_managed_token(presented) else {
            return Err(ActivationError::Unauthorized);
        };
        let presented_hash = sha256_hex(secret_hex.as_bytes());
        let inner = self.inner.lock().expect("token store lock poisoned");
        let Some(rec) = inner.records.get(id) else {
            return Err(ActivationError::Unauthorized);
        };
        if !constant_time_eq(rec.secret_hash.as_bytes(), presented_hash.as_bytes()) {
            return Err(ActivationError::Unauthorized);
        }
        check_activation_record(rec, now)
    }

    /// Atomically redeems one use of an activation token, persisting the updated `uses_count`.
    pub fn redeem_activation(
        &self,
        token_id: &str,
        peer: SocketAddr,
    ) -> Result<ActivationTokenInfo, ActivationError> {
        self.redeem_activation_at(token_id, peer, now_secs())
    }

    /// Like [`Self::redeem_activation`] with an explicit clock (unix seconds), for tests.
    pub fn redeem_activation_at(
        &self,
        token_id: &str,
        peer: SocketAddr,
        now: u64,
    ) -> Result<ActivationTokenInfo, ActivationError> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let (prev_uses, prev_last_used_at, prev_last_used_peer, info) = {
            let Some(rec) = inner.records.get_mut(token_id) else {
                return Err(ActivationError::Unauthorized);
            };
            check_activation_record(rec, now)?;
            let prev_uses = rec.uses_count;
            let prev_last_used_at = rec.last_used_at;
            let prev_last_used_peer = rec.last_used_peer.clone();
            rec.uses_count = rec.uses_count.saturating_add(1);
            rec.last_used_at = Some(now);
            rec.last_used_peer = Some(peer.to_string());
            let info = activation_info_from_record(rec);
            (prev_uses, prev_last_used_at, prev_last_used_peer, info)
        };
        if let Err(err) = inner.save_to_disk() {
            if let Some(rec) = inner.records.get_mut(token_id) {
                rec.uses_count = prev_uses;
                rec.last_used_at = prev_last_used_at;
                rec.last_used_peer = prev_last_used_peer;
            }
            return Err(ActivationError::PersistenceFailed(format!("{err:#}")));
        }
        Ok(info)
    }
}

fn check_activation_record(
    rec: &TokenRecord,
    now: u64,
) -> Result<ActivationTokenInfo, ActivationError> {
    if rec.role != Role::Worker {
        return Err(ActivationError::Unauthorized);
    }
    match rec.status {
        TokenStatus::Active => {}
        TokenStatus::Frozen => return Err(ActivationError::Frozen),
        TokenStatus::Revoked => return Err(ActivationError::Unauthorized),
    }
    if rec.expires_at.is_some_and(|e| now >= e) {
        return Err(ActivationError::Expired);
    }
    if rec.max_uses.is_some_and(|m| rec.uses_count >= m) {
        return Err(ActivationError::Exhausted);
    }
    if !rec.activation && rec.enroll && rec.bound_worker.is_some() {
        return Err(ActivationError::Exhausted);
    }
    Ok(activation_info_from_record(rec))
}

fn activation_info_from_record(rec: &TokenRecord) -> ActivationTokenInfo {
    ActivationTokenInfo {
        token_id: rec.id.clone(),
        token_name: rec.name.clone(),
        allowed_tags: rec.allowed_tags.clone(),
        reactivate_worker_id: rec.reactivate_worker_id.clone(),
        require_approval: rec.require_approval,
        remaining_uses: rec.max_uses.map(|m| m.saturating_sub(rec.uses_count)),
        debug_unlimited: rec.debug_unlimited,
    }
}
