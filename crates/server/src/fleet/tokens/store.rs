use super::*;

/// Upper bound on concurrently valid non-Main internal agent controller tokens.
const MAX_INTERNAL_CTL_TOKENS: usize = 64;

impl TokenStore {
    /// Initializes a token store, optionally loading persisted managed tokens from `path`
    /// and registering synthetic in-memory CLI tokens.
    pub fn new(
        path: Option<PathBuf>,
        cli_legacy: Option<String>,
        cli_worker: Option<String>,
        cli_ctl: Option<String>,
    ) -> anyhow::Result<Self> {
        let mut records = HashMap::new();
        if let Some(ref p) = path
            && p.exists()
        {
            verify_secure_file_permissions(p)?;
            let raw = std::fs::read_to_string(p)
                .with_context(|| format!("failed to read token store {p:?}"))?;
            let parsed: PersistedStore = serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse token store {p:?}"))?;
            if parsed.version != 1 {
                bail!(
                    "unsupported token store version {} in {p:?}",
                    parsed.version
                );
            }
            for rec in parsed.tokens {
                records.insert(rec.id.clone(), rec);
            }
        }
        Self::init_with_records(path, None, records, cli_legacy, cli_worker, cli_ctl)
    }

    /// Initializes a token store backed by `db`.
    pub fn new_with_db(
        path: Option<PathBuf>,
        cli_legacy: Option<String>,
        cli_worker: Option<String>,
        cli_ctl: Option<String>,
        db: Arc<crate::db::ServerDb>,
    ) -> anyhow::Result<Self> {
        let mut records = HashMap::new();
        for rec in db.load_tokens()? {
            records.insert(rec.id.clone(), rec);
        }
        Self::init_with_records(path, Some(db), records, cli_legacy, cli_worker, cli_ctl)
    }

    fn init_with_records(
        path: Option<PathBuf>,
        db: Option<Arc<crate::db::ServerDb>>,
        records: HashMap<String, TokenRecord>,
        cli_legacy: Option<String>,
        cli_worker: Option<String>,
        cli_ctl: Option<String>,
    ) -> anyhow::Result<Self> {
        // G8: refuse empty CLI secrets up front (an empty secret would authenticate anyone
        // presenting an empty token string) and warn about weak ones.
        for (name, val) in [
            ("CLI --token", &cli_legacy),
            ("CLI --worker-token", &cli_worker),
            ("CLI --ctl-token", &cli_ctl),
        ] {
            if let Some(raw) = val {
                if raw.trim().is_empty() {
                    bail!(
                        "{name} must not be empty (omit the flag instead of passing an empty value)"
                    );
                }
                warn_if_weak_secret(name, raw);
            }
        }

        let now = now_secs();
        let make_cli = |id: &'static str, name: &'static str, role: Role, val: Option<String>| {
            val.map(|raw| CliTokenEntry {
                id,
                name,
                role,
                status: TokenStatus::Active,
                secret_hash: sha256_hex(raw.as_bytes()),
                created_at: now,
                last_used_at: None,
                last_used_peer: None,
            })
        };

        Ok(Self {
            inner: Mutex::new(TokenStoreInner {
                path,
                db,
                records,
                cli_legacy: make_cli("cli:legacy", "CLI --token", Role::Client, cli_legacy),
                cli_worker: make_cli("cli:worker", "CLI --worker-token", Role::Worker, cli_worker),
                cli_ctl: make_cli("cli:ctl", "CLI --ctl-token", Role::Ctl, cli_ctl),
                internal_ctl_hashes: Vec::new(),
                internal_main_ctl_hash: None,
                last_flush: None,
                expiry_reported: std::collections::HashSet::new(),
            }),
        })
    }

    /// Returns the default path for `tokens.json`:
    /// `$MINI_HARNESS_CONFIG_DIR/tokens.json` -> `$XDG_CONFIG_HOME/mini_harness/tokens.json`
    /// -> `~/.config/mini_harness/tokens.json`.
    pub fn default_token_store_path() -> PathBuf {
        resolve_token_store_path(
            std::env::var_os("MINI_HARNESS_CONFIG_DIR").as_deref(),
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }

    fn register_internal_ctl_slot(&self, is_main: bool) -> anyhow::Result<String> {
        let secret = format!("mhi_{}", random_hex_secure(32)?);
        let hash = sha256_hex(secret.as_bytes());
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        if is_main {
            inner.internal_main_ctl_hash = Some(hash);
        } else {
            if inner.internal_ctl_hashes.len() >= MAX_INTERNAL_CTL_TOKENS {
                inner.internal_ctl_hashes.remove(0);
            }
            inner.internal_ctl_hashes.push(hash);
        }
        Ok(secret)
    }

    /// Generates and registers an ephemeral in-memory controller token for the internal admin agent.
    ///
    /// Never persisted to disk and only valid on loopback connections for `Role::Ctl`.
    pub fn register_internal_ctl_token(&self) -> anyhow::Result<String> {
        self.register_internal_ctl_slot(false)
    }

    /// Generates and registers an ephemeral in-memory controller token for the server Main Agent.
    ///
    /// Never persisted to disk and only valid on loopback connections for `Role::Ctl`.
    pub fn register_internal_main_ctl_token(&self) -> anyhow::Result<String> {
        self.register_internal_ctl_slot(true)
    }

    /// Authenticates a connection for `expected_role`, enforcing strict role separation,
    /// constant-time digest verification, frozen/revoked checks, and safe open-mode rules.
    pub fn authenticate(
        &self,
        expected_role: Role,
        presented: Option<&str>,
        peer: SocketAddr,
    ) -> Result<AuthIdentity, &'static str> {
        self.authenticate_at(expected_role, presented, peer, now_secs())
    }

    /// Like [`Self::authenticate`] with an explicit clock (unix seconds), for tests.
    pub fn authenticate_at(
        &self,
        expected_role: Role,
        presented: Option<&str>,
        peer: SocketAddr,
        now: u64,
    ) -> Result<AuthIdentity, &'static str> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let peer_str = peer.to_string();

        let Some(raw) = presented else {
            if inner.role_is_open(expected_role, peer) {
                return Ok(AuthIdentity {
                    token_id: format!("open:{expected_role}"),
                    token_name: format!("Open ({expected_role})"),
                    role: expected_role,
                    source: TokenSource::Cli,
                    scope: None,
                    admin_level: None,
                    enroll: false,
                });
            }
            return Err("unauthorized");
        };

        // 1. Ephemeral internal agent controller tokens (loopback + Ctl only).
        if expected_role == Role::Ctl
            && peer.ip().is_loopback()
            && (inner.internal_main_ctl_hash.is_some() || !inner.internal_ctl_hashes.is_empty())
        {
            let presented_hash = sha256_hex(raw.as_bytes());
            if let Some(ref main_hash) = inner.internal_main_ctl_hash
                && constant_time_eq(main_hash.as_bytes(), presented_hash.as_bytes())
            {
                return Ok(AuthIdentity {
                    token_id: INTERNAL_MAIN_AGENT_TOKEN_ID.to_string(),
                    token_name: "Main Agent".to_string(),
                    role: Role::Ctl,
                    source: TokenSource::Managed,
                    scope: None,
                    admin_level: None,
                    enroll: false,
                });
            }
            let mut internal_match = false;
            for internal_hash in &inner.internal_ctl_hashes {
                internal_match |=
                    constant_time_eq(internal_hash.as_bytes(), presented_hash.as_bytes());
            }
            if internal_match {
                return Ok(AuthIdentity {
                    token_id: INTERNAL_ADMIN_AGENT_TOKEN_ID.to_string(),
                    token_name: "Admin Agent".to_string(),
                    role: Role::Ctl,
                    source: TokenSource::Managed,
                    scope: None,
                    admin_level: None,
                    enroll: false,
                });
            }
        }

        // 2. Managed token (`mht_<id>_<64hex>`).
        if raw.starts_with("mht_") {
            let Some((id, secret_hex)) = parse_managed_token(raw) else {
                return Err("unauthorized");
            };
            let presented_hash = sha256_hex(secret_hex.as_bytes());
            let Some(record) = inner.records.get_mut(id) else {
                return Err("unauthorized");
            };
            if !constant_time_eq(record.secret_hash.as_bytes(), presented_hash.as_bytes()) {
                return Err("unauthorized");
            }
            if record.role != expected_role {
                return Err("unauthorized");
            }
            match record.status {
                TokenStatus::Active => {}
                TokenStatus::Frozen => return Err("token_frozen"),
                TokenStatus::Revoked => return Err("unauthorized"),
            }
            if record.expires_at.is_some_and(|e| now >= e) {
                return Err("token_expired");
            }
            record.last_used_at = Some(now);
            record.last_used_peer = Some(peer_str);
            let identity = AuthIdentity {
                token_id: record.id.clone(),
                token_name: record.name.clone(),
                role: record.role,
                source: TokenSource::Managed,
                scope: record.scope.clone(),
                admin_level: record.admin_level,
                enroll: record.enroll,
            };
            inner.maybe_flush_last_used();
            return Ok(identity);
        }

        // 3. Synthetic CLI tokens with strict role separation.
        let presented_hash = sha256_hex(raw.as_bytes());
        match expected_role {
            Role::Worker => {
                let target = if inner.cli_worker.is_some() {
                    inner.cli_worker.as_mut()
                } else {
                    inner.cli_legacy.as_mut()
                };
                authenticate_cli_entry(target, &presented_hash, Role::Worker, now, &peer_str)
            }
            Role::Client => {
                // G5: roles are disjoint. Only the legacy `--token` (a client credential)
                // may open a client (ACP) connection; the CLI worker token
                // (`--worker-token`) is a worker credential and can never be reused as a
                // legacy ACP client.
                if let Some(ref mut legacy) = inner.cli_legacy
                    && constant_time_eq(legacy.secret_hash.as_bytes(), presented_hash.as_bytes())
                {
                    if legacy.status != TokenStatus::Active {
                        return Err("token_frozen");
                    }
                    legacy.last_used_at = Some(now);
                    legacy.last_used_peer = Some(peer_str);
                    return Ok(AuthIdentity {
                        token_id: legacy.id.to_string(),
                        token_name: legacy.name.to_string(),
                        role: Role::Client,
                        source: TokenSource::Cli,
                        scope: None,
                        admin_level: None,
                        enroll: false,
                    });
                }
                Err("unauthorized")
            }
            Role::Ctl => {
                let target = if inner.cli_ctl.is_some() {
                    inner.cli_ctl.as_mut()
                } else {
                    inner.cli_legacy.as_mut()
                };
                authenticate_cli_entry(target, &presented_hash, Role::Ctl, now, &peer_str)
            }
            // The CLI `--admin-token` is handled by `AdminAuth`, not the token store.
            Role::Admin => Err("unauthorized"),
        }
    }

    /// Re-checks whether `token_id` is currently active (TOCTOU guard after registry insertion).
    pub fn is_token_active(&self, token_id: &str) -> bool {
        if token_id.starts_with("open:") || token_id.starts_with("internal:") {
            return true;
        }
        let inner = self.inner.lock().expect("token store lock poisoned");
        match token_id {
            "cli:legacy" => inner
                .cli_legacy
                .as_ref()
                .is_some_and(|e| e.status == TokenStatus::Active),
            "cli:worker" => inner
                .cli_worker
                .as_ref()
                .is_some_and(|e| e.status == TokenStatus::Active),
            "cli:ctl" => inner
                .cli_ctl
                .as_ref()
                .is_some_and(|e| e.status == TokenStatus::Active),
            other => inner.records.get(other).is_some_and(|r| {
                r.status == TokenStatus::Active && r.expires_at.is_none_or(|e| now_secs() < e)
            }),
        }
    }

    /// Returns `true` when `token_id` refers to a managed token whose status is `Revoked`.
    /// Synthetic or unknown principals (e.g. `"telegram"`, `"local"`, `"cli:admin"`) return `false`.
    pub fn is_token_revoked(&self, token_id: &str) -> bool {
        let inner = self.inner.lock().expect("token store lock poisoned");
        inner
            .records
            .get(token_id)
            .is_some_and(|r| r.status == TokenStatus::Revoked)
    }

    /// Returns a live, secret-free grant snapshot for managed token `id`, if it exists.
    pub fn live_managed_grant(&self, id: &str) -> Option<LiveTokenGrant> {
        self.live_managed_grant_at(id, now_secs())
    }

    /// Like [`Self::live_managed_grant`] with an explicit clock (unix seconds), for tests.
    pub fn live_managed_grant_at(&self, id: &str, now: u64) -> Option<LiveTokenGrant> {
        let inner = self.inner.lock().expect("token store lock poisoned");
        let rec = inner.records.get(id)?;
        let active = rec.status == TokenStatus::Active && rec.expires_at.is_none_or(|e| now < e);
        Some(LiveTokenGrant {
            token_id: rec.id.clone(),
            token_name: rec.name.clone(),
            role: rec.role,
            active,
            scope: rec.scope.clone(),
            admin_level: rec.admin_level,
        })
    }

    /// Re-verifies caller provenance for remote worker dispatch: fails closed on missing,
    /// internal (`internal:*`), revoked, frozen, expired, or unrecognized principals.
    ///
    /// Returns `Ok(Some(grant))` for an active managed token, or `Ok(None)` for a recognized
    /// active non-managed principal (`cli:admin`, active `cli:ctl`/`cli:legacy`, `tg:<id>`,
    /// `open:ctl`).
    pub fn verify_principal_token(
        &self,
        token_id: &str,
    ) -> Result<Option<LiveTokenGrant>, &'static str> {
        self.verify_principal_token_at(token_id, now_secs())
    }

    /// Like [`Self::verify_principal_token`] with an explicit clock (unix seconds), for tests.
    pub fn verify_principal_token_at(
        &self,
        token_id: &str,
        now: u64,
    ) -> Result<Option<LiveTokenGrant>, &'static str> {
        let id = token_id.trim();
        if id.is_empty() || id.starts_with("internal:") || id == "main-inbox" {
            return Err("missing or disallowed caller provenance");
        }
        let inner = self.inner.lock().expect("token store lock poisoned");
        match id {
            "cli:admin" => return Ok(None),
            "cli:ctl" => {
                return match inner.cli_ctl.as_ref() {
                    Some(e) if e.status == TokenStatus::Active => Ok(None),
                    Some(_) => Err("token_frozen"),
                    None => Err("token_not_found"),
                };
            }
            "cli:legacy" => {
                return match inner.cli_legacy.as_ref() {
                    Some(e) if e.status == TokenStatus::Active => Ok(None),
                    Some(_) => Err("token_frozen"),
                    None => Err("token_not_found"),
                };
            }
            "cli:worker" => return Err("worker token cannot invoke worker tools"),
            "open:ctl" => {
                let has_ctl_auth = inner.cli_ctl.is_some()
                    || inner.cli_legacy.is_some()
                    || inner.records.values().any(|r| r.role == Role::Ctl);
                return if has_ctl_auth {
                    Err("open mode disabled")
                } else {
                    Ok(None)
                };
            }
            _ => {}
        }
        if let Some(rest) = id.strip_prefix("tg:") {
            return if !rest.is_empty() {
                Ok(None)
            } else {
                Err("invalid telegram principal")
            };
        }
        if let Some(rec) = inner.records.get(id) {
            match rec.status {
                TokenStatus::Active => {}
                TokenStatus::Frozen => return Err("token_frozen"),
                TokenStatus::Revoked => return Err("token_revoked"),
            }
            if rec.expires_at.is_some_and(|e| now >= e) {
                return Err("token_expired");
            }
            return Ok(Some(LiveTokenGrant {
                token_id: rec.id.clone(),
                token_name: rec.name.clone(),
                role: rec.role,
                active: true,
                scope: rec.scope.clone(),
                admin_level: rec.admin_level,
            }));
        }
        if id.starts_with("tk_") {
            return Err("token_not_found");
        }
        Err("unrecognized caller provenance")
    }

    /// Creates a new managed token for `role`, persists it atomically, and returns the
    /// one-time plaintext wire secret (`mht_<id>_<64hex>`).
    pub fn create(&self, name: &str, role: Role) -> anyhow::Result<CreatedToken> {
        self.create_with(name, role, CreateTokenOpts::default())
    }

    /// Like [`Self::create`] with an optional TTL and (ctl-only) scope.
    pub fn create_with(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
    ) -> anyhow::Result<CreatedToken> {
        self.create_with_at(name, role, opts, now_secs())
    }

    /// Like [`Self::create_with`] with an explicit clock (unix seconds), for tests.
    pub fn create_with_at(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
        now: u64,
    ) -> anyhow::Result<CreatedToken> {
        let valid_name = validate_token_name(name)?;
        let effective_ttl = if opts.enroll {
            if role != Role::Worker {
                bail!("enrollment tokens must have role worker (role is {role})");
            }
            Some(
                opts.ttl_secs
                    .unwrap_or(DEFAULT_ENROLL_TTL_SECS)
                    .clamp(MIN_ENROLL_TTL_SECS, MAX_ENROLL_TTL_SECS),
            )
        } else {
            if let Some(ttl) = opts.ttl_secs
                && !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl)
            {
                bail!("ttl_secs must be between {MIN_TOKEN_TTL_SECS} and {MAX_TOKEN_TTL_SECS}");
            }
            opts.ttl_secs
        };
        let scope = match opts.scope {
            Some(sc) => {
                if role != Role::Ctl {
                    bail!("scope is only supported for ctl tokens (role is {role})");
                }
                sc.normalized()?
            }
            None => None,
        };
        let admin_level = match (role, opts.admin_level) {
            (Role::Admin, Some(level)) => Some(level),
            (Role::Admin, None) => {
                bail!("admin tokens require an admin_level (viewer, operator, or admin)")
            }
            (_, Some(_)) => bail!("admin_level is only supported for admin tokens"),
            (_, None) => None,
        };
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
            role,
            status: TokenStatus::Active,
            secret_hash,
            created_at: now,
            last_used_at: None,
            last_used_peer: None,
            expires_at: effective_ttl.map(|t| now.saturating_add(t)),
            scope,
            admin_level,
            enroll: opts.enroll,
            bound_worker: None,
            max_uses: None,
            uses_count: 0,
            debug_unlimited: false,
            activation: false,
            allowed_tags: Vec::new(),
            reactivate_worker_id: None,
            require_approval: None,
        };

        let view = record_to_view_at(&record, now);
        inner.records.insert(id.clone(), record);
        if let Err(err) = inner.save_to_disk() {
            inner.records.remove(&id);
            return Err(err);
        }

        Ok(CreatedToken { view, secret })
    }

    /// Transitions a managed or synthetic CLI token to `new_status`.
    ///
    /// `Revoked` is terminal for managed tokens. Synthetic `cli:*` tokens may be
    /// frozen or unfrozen in memory, but cannot be revoked.
    pub fn set_status(&self, id: &str, new_status: TokenStatus) -> anyhow::Result<TokenRecord> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        if id.starts_with("cli:") {
            if new_status == TokenStatus::Revoked {
                bail!("CLI token `{id}` cannot be revoked (freeze it or restart without the flag)");
            }
            let entry = match id {
                "cli:legacy" => inner.cli_legacy.as_mut(),
                "cli:worker" => inner.cli_worker.as_mut(),
                "cli:ctl" => inner.cli_ctl.as_mut(),
                _ => None,
            }
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found"))?;
            entry.status = new_status;
            return Ok(entry.to_record());
        }

        let Some(prev_status) = inner.records.get(id).map(|r| r.status) else {
            bail!("token `{id}` not found");
        };
        if prev_status == TokenStatus::Revoked {
            bail!("token `{id}` is revoked (terminal state)");
        }
        if let Some(rec) = inner.records.get_mut(id) {
            rec.status = new_status;
        }
        if let Err(err) = inner.save_to_disk() {
            if let Some(rec) = inner.records.get_mut(id) {
                rec.status = prev_status;
            }
            return Err(err);
        }
        Ok(inner.records.get(id).expect("checked above").clone())
    }

    /// Sets the expiry of a managed, expiring token to `ttl_secs` from now; with `rotate` a
    /// new secret replaces the old one. Never produces an unlimited token.
    pub fn renew(
        &self,
        id: &str,
        ttl_secs: u64,
        rotate: bool,
    ) -> anyhow::Result<(TokenView, Option<String>)> {
        self.renew_at(id, ttl_secs, rotate, now_secs())
    }

    /// Like [`Self::renew`] with an explicit clock (unix seconds), for tests.
    pub fn renew_at(
        &self,
        id: &str,
        ttl_secs: u64,
        rotate: bool,
        now: u64,
    ) -> anyhow::Result<(TokenView, Option<String>)> {
        if !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl_secs) {
            bail!("ttl_secs must be between {MIN_TOKEN_TTL_SECS} and {MAX_TOKEN_TTL_SECS}");
        }
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let Some(previous) = inner.records.get(id).cloned() else {
            bail!("token `{id}` not found");
        };
        match previous.status {
            TokenStatus::Active => {}
            TokenStatus::Frozen => bail!("token `{id}` is frozen; unfreeze it before renewing"),
            TokenStatus::Revoked => bail!("token `{id}` is revoked (terminal state)"),
        }
        if previous.enroll || previous.activation || previous.debug_unlimited {
            bail!("enrollment, activation and debug tokens cannot be renewed; create a new one");
        }
        if previous.expires_at.is_none() {
            bail!("token `{id}` has no expiry to renew");
        }
        let mut record = previous.clone();
        record.expires_at = Some(now.saturating_add(ttl_secs));
        let secret = if rotate {
            let secret_hex = random_hex_secure(32)?;
            record.secret_hash = sha256_hex(secret_hex.as_bytes());
            Some(format!("mht_{id}_{secret_hex}"))
        } else {
            None
        };
        let view = record_to_view_at(&record, now);
        inner.records.insert(id.to_string(), record);
        if let Err(err) = inner.save_to_disk() {
            inner.records.insert(id.to_string(), previous);
            return Err(err);
        }
        inner.expiry_reported.remove(id);
        Ok((view, secret))
    }

    /// Returns all managed tokens and configured synthetic CLI tokens.
    pub fn list(&self) -> Vec<TokenView> {
        let inner = self.inner.lock().expect("token store lock poisoned");
        let mut out = Vec::new();
        for entry in [&inner.cli_worker, &inner.cli_ctl, &inner.cli_legacy]
            .into_iter()
            .flatten()
        {
            out.push(entry.to_view());
        }
        let mut managed: Vec<&TokenRecord> = inner.records.values().collect();
        managed.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        for rec in managed {
            out.push(record_to_view(rec));
        }
        out
    }

    /// Ids of managed tokens that are still `Active` but past their expiry at `now`.
    pub fn expired_active_ids(&self, now: u64) -> Vec<String> {
        let inner = self.inner.lock().expect("token store lock poisoned");
        let mut ids: Vec<String> = inner
            .records
            .values()
            .filter(|r| r.status == TokenStatus::Active && r.expires_at.is_some_and(|e| now >= e))
            .map(|r| r.id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Returns `true` the first time `id` is reported as expired (for audit de-duplication).
    pub fn mark_expiry_reported(&self, id: &str) -> bool {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        inner.expiry_reported.insert(id.to_string())
    }

    /// Expiry time and name of a managed token, if any.
    pub fn expiry_info(&self, id: &str) -> Option<(String, Option<u64>)> {
        let inner = self.inner.lock().expect("token store lock poisoned");
        inner
            .records
            .get(id)
            .map(|r| (r.name.clone(), r.expires_at))
    }
}

impl TokenStoreInner {
    pub(super) fn role_is_open(&self, role: Role, peer: SocketAddr) -> bool {
        let has_cli = match role {
            Role::Worker => self.cli_worker.is_some() || self.cli_legacy.is_some(),
            // G5: the worker CLI token no longer *authenticates* as a client, but its
            // presence still closes open (unauthenticated) client mode — the operator
            // configured explicit credentials, so no anonymous ACP clients.
            Role::Client => self.cli_legacy.is_some() || self.cli_worker.is_some(),
            Role::Ctl => self.cli_ctl.is_some() || self.cli_legacy.is_some(),
            // Admin panel credentials are never "open".
            Role::Admin => return false,
        };
        if has_cli {
            return false;
        }
        if self.records.values().any(|r| r.role == role) {
            return false;
        }
        if role == Role::Ctl && !peer.ip().is_loopback() {
            return false;
        }
        true
    }
}

fn authenticate_cli_entry(
    entry: Option<&mut CliTokenEntry>,
    presented_hash: &str,
    role: Role,
    now: u64,
    peer_str: &str,
) -> Result<AuthIdentity, &'static str> {
    let Some(cli) = entry else {
        return Err("unauthorized");
    };
    if !constant_time_eq(cli.secret_hash.as_bytes(), presented_hash.as_bytes()) {
        return Err("unauthorized");
    }
    if cli.status != TokenStatus::Active {
        return Err("token_frozen");
    }
    cli.last_used_at = Some(now);
    cli.last_used_peer = Some(peer_str.to_string());
    Ok(AuthIdentity {
        token_id: cli.id.to_string(),
        token_name: cli.name.to_string(),
        role,
        source: TokenSource::Cli,
        scope: None,
        admin_level: None,
        enroll: false,
    })
}
