use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::bail;
use ring::digest::{SHA256, digest};

use crate::admin::http::HttpRequest;
use crate::admin::totp::TotpStore;
use crate::fleet::proto::{constant_time_eq, random_hex_secure};
use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::{AdminLevel, Role, TokenStore};

const SESSION_ABSOLUTE_TTL: Duration = Duration::from_secs(12 * 3600);
const SESSION_IDLE_TTL: Duration = Duration::from_secs(3600);
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const RATE_LIMIT_MAX_ATTEMPTS: u32 = 5;
/// G8: IP-wide bearer failure budget across distinct tokens per window. Higher than the
/// per-token budget so NAT'd clients with correct tokens are not locked out, while token
/// rotation still cannot bypass the limiter.
const BEARER_IP_MAX_FAILURES: u32 = 100;
const MAX_ACTIVE_SESSIONS: usize = 1024;
pub const SESSION_COOKIE_NAME: &str = "mh_admin";
/// Sensitive actions require a (re-)authentication of the cookie session within this window.
pub const STEP_UP_WINDOW: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone)]
struct AdminSession {
    csrf_token: String,
    principal: AdminPrincipal,
    created_at: Instant,
    last_seen: Instant,
    /// Last time the admin credential (and TOTP, if enrolled) was verified for step-up.
    /// `None` when a session was opened while TOTP was already enrolled and has not yet
    /// completed TOTP step-up verification.
    reauth_at: Option<Instant>,
    /// Step-up was granted for the whole session (U9).
    remember_step_up: bool,
    /// Identity-provider groups of an SSO session (R11); `None` for token logins.
    sso_groups: Option<Vec<String>>,
}

/// SSO sessions have no backing token and a shorter absolute lifetime.
const SSO_SESSION_TTL: Duration = Duration::from_secs(8 * 3600);
pub const SSO_TOKEN_ID_PREFIX: &str = "oidc:";

#[derive(Debug, Clone, Copy)]
struct RateLimitEntry {
    window_start: Instant,
    failures: u32,
}

/// Synthetic token id of the `--admin-token` credential.
pub const CLI_ADMIN_TOKEN_ID: &str = "cli:admin";

/// Who is behind an authenticated admin request / session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminPrincipal {
    pub level: AdminLevel,
    pub token_id: String,
    pub token_name: String,
}

/// An authenticated admin request: transport kind plus the caller's principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminIdentity {
    pub kind: AuthKind,
    pub principal: AdminPrincipal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthKind {
    Bearer,
    Cookie { sid: String, csrf_token: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    Unauthorized(&'static str),
    Forbidden(&'static str),
    RateLimited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginError {
    RateLimited,
    InvalidToken,
}

/// Result of [`AdminAuth::reauthenticate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReauthError {
    RateLimited,
    /// Wrong token, or a valid token of a *different* principal than the session's.
    InvalidToken,
    /// TOTP is enrolled for this subject and no TOTP or recovery code was supplied.
    TotpRequired,
    /// Supplied TOTP or recovery code was invalid or replayed.
    InvalidTotp,
    /// Not a cookie session (bearer requests present the token on every call).
    NotASession,
    SessionGone,
}

pub struct AdminAuth {
    token_hash: String,
    /// Managed admin-panel tokens (`Role::Admin`); `None` = only `--admin-token`.
    tokens: Option<Arc<TokenStore>>,
    /// Per-subject TOTP 2FA enrollments.
    totp: Arc<TotpStore>,
    allowed_hosts: HashSet<String>,
    sessions: Mutex<HashMap<String, AdminSession>>,
    rate_limits: Mutex<HashMap<IpAddr, RateLimitEntry>>,
    /// Dedicated per-IP failure counter for TOTP/recovery verification so a successful
    /// token login (`POST /api/login`) cannot clear TOTP brute-force lockouts.
    totp_rate_limits: Mutex<HashMap<IpAddr, RateLimitEntry>>,
    /// Per-`(IP, token hash)` failure counters for `Authorization: Bearer` attempts (G8),
    /// so brute-forcing a weak `--admin-token` via the API is bounded like login.
    bearer_rate_limits: Mutex<HashMap<(IpAddr, String), RateLimitEntry>>,
    /// Per-IP aggregate failure counter across *distinct* bearer tokens (G8): rotating
    /// candidate tokens gives each `(IP, token)` key a fresh budget, so the per-IP budget
    /// is what actually bounds a brute force. Higher threshold than login to keep NAT'd
    /// clients with correct tokens working.
    bearer_ip_failures: Mutex<HashMap<IpAddr, RateLimitEntry>>,
    /// `None` disables step-up.
    step_up_window: RwLock<Option<Duration>>,
    remember_allowed: bool,
    max_failures: u32,
    failure_window: Duration,
}

impl AdminAuth {
    /// Creates `AdminAuth` with a SHA-256 hashed admin token and strict `Host` allowlist.
    ///
    /// When `provided_token` is `None`, generates a 24-byte random hex token and returns it once.
    pub fn new(
        bound_addr: SocketAddr,
        configured_listen: &str,
        provided_token: Option<&str>,
        extra_hosts: &[String],
    ) -> anyhow::Result<(Self, Option<String>)> {
        let (raw_token, generated) = match provided_token {
            Some(tok) => {
                if tok.trim().is_empty() {
                    bail!("--admin-token must not be empty");
                }
                // G8: warn (never log the value) when the CLI admin token looks weak.
                crate::fleet::tokens::warn_if_weak_secret("--admin-token", tok);
                (tok.to_string(), None)
            }
            None => {
                let gen_tok = random_hex_secure(24)?;
                (gen_tok.clone(), Some(gen_tok))
            }
        };

        let allowed_hosts = build_allowed_hosts(bound_addr, configured_listen, extra_hosts);

        Ok((
            Self {
                token_hash: sha256_hex(raw_token.as_bytes()),
                tokens: None,
                totp: Arc::new(TotpStore::open(None).expect("in-memory totp store")),
                allowed_hosts,
                sessions: Mutex::new(HashMap::new()),
                rate_limits: Mutex::new(HashMap::new()),
                totp_rate_limits: Mutex::new(HashMap::new()),
                bearer_rate_limits: Mutex::new(HashMap::new()),
                bearer_ip_failures: Mutex::new(HashMap::new()),
                step_up_window: RwLock::new(Some(STEP_UP_WINDOW)),
                remember_allowed: true,
                max_failures: RATE_LIMIT_MAX_ATTEMPTS,
                failure_window: RATE_LIMIT_WINDOW,
            },
            generated,
        ))
    }

    /// Overrides the step-up window (default [`STEP_UP_WINDOW`]; tests use a tiny one).
    pub fn with_step_up_window(self, window: Duration) -> Self {
        self.set_step_up_window(Some(window));
        self
    }

    /// Changes the step-up policy at runtime (`None` disables it). Session-long grants are
    /// dropped so a tightened policy takes effect immediately.
    pub fn set_step_up_window(&self, window: Option<Duration>) {
        *self
            .step_up_window
            .write()
            .expect("step-up window lock poisoned") = window;
        for s in self
            .sessions
            .lock()
            .expect("sessions lock poisoned")
            .values_mut()
        {
            s.remember_step_up = false;
        }
    }

    /// Whether sessions may ask to keep step-up for their whole lifetime.
    pub fn with_remember_allowed(mut self, allowed: bool) -> Self {
        self.remember_allowed = allowed;
        self
    }

    /// Failed-authentication budget per IP and window.
    pub fn with_rate_limit(mut self, max_failures: u32, window: Duration) -> Self {
        self.max_failures = max_failures.max(1);
        self.failure_window = window;
        self
    }

    /// Keeps step-up valid for the rest of this cookie session; `false` if not allowed
    /// or when TOTP 2FA is enrolled for this subject.
    /// Call only right after a successful [`Self::reauthenticate`].
    pub fn remember_step_up(&self, identity: &AdminIdentity) -> bool {
        let AuthKind::Cookie { sid, .. } = &identity.kind else {
            return false;
        };
        if !self.remember_allowed || self.totp.is_enrolled(&identity.principal.token_id) {
            return false;
        }
        let mut sessions = self.sessions.lock().expect("sessions lock poisoned");
        sessions
            .get_mut(sid.as_str())
            .map(|s| s.remember_step_up = true)
            .is_some()
    }

    /// Refreshes the cookie session's `reauth_at` timestamp (e.g. upon TOTP confirmation),
    /// and clears session-long step-up grants (and other sessions' pre-TOTP step-up freshness)
    /// across all sessions of this principal when TOTP is enrolled.
    pub fn refresh_reauth(&self, identity: &AdminIdentity) {
        let enrolled = self.totp.is_enrolled(&identity.principal.token_id);
        let current_sid = match &identity.kind {
            AuthKind::Cookie { sid, .. } => Some(sid.as_str()),
            AuthKind::Bearer => None,
        };
        let now = Instant::now();
        let mut sessions = self.sessions.lock().expect("sessions lock poisoned");
        if enrolled {
            for (sid, s) in sessions.iter_mut() {
                if s.principal.token_id == identity.principal.token_id {
                    s.remember_step_up = false;
                    if current_sid != Some(sid.as_str()) {
                        s.reauth_at = None;
                    }
                }
            }
        }
        if let Some(sid) = current_sid
            && let Some(session) = sessions.get_mut(sid)
        {
            session.reauth_at = Some(now);
            if enrolled {
                session.remember_step_up = false;
            }
        }
    }

    /// Enables managed admin-panel tokens (role `admin`, any [`AdminLevel`]) from `tokens`.
    pub fn with_tokens(mut self, tokens: Arc<TokenStore>) -> Self {
        self.tokens = Some(tokens);
        self
    }

    /// Attaches a persistent [`TotpStore`] for step-up TOTP 2FA.
    pub fn with_totp(mut self, totp: Arc<TotpStore>) -> Self {
        self.totp = totp;
        self
    }

    /// Accessor for the attached [`TotpStore`].
    pub fn totp(&self) -> &Arc<TotpStore> {
        &self.totp
    }

    /// Whether the IP is currently blocked by the dedicated per-IP TOTP failure rate limiter.
    pub fn is_totp_rate_limited(&self, ip: IpAddr) -> bool {
        self.is_totp_rate_limited_at(ip, Instant::now())
    }

    /// Records a failed TOTP/recovery attempt against the dedicated per-IP TOTP rate limiter.
    pub fn note_totp_failure(&self, ip: IpAddr) {
        self.note_totp_failure_at(ip, Instant::now());
    }

    /// Clears the dedicated per-IP TOTP failure counter after a valid TOTP/recovery verification.
    /// Never called by [`Self::login`].
    pub fn clear_totp_failures(&self, ip: IpAddr) {
        self.totp_rate_limits
            .lock()
            .expect("rate limit lock poisoned")
            .remove(&ip);
    }

    /// Returns `true` when `req` is backed by an active SSO cookie session (`sso_groups.is_some()`).
    pub fn session_is_sso(&self, req: &HttpRequest) -> bool {
        if extract_bearer_token(req).is_some() {
            return false;
        }
        let Some(sid) = extract_session_cookie(req) else {
            return false;
        };
        let now = Instant::now();
        let sessions = self.sessions.lock().expect("sessions lock poisoned");
        sessions
            .get(sid)
            .is_some_and(|s| !is_session_expired(s, now) && s.sso_groups.is_some())
    }

    /// Verifies a presented admin credential: the CLI `--admin-token` (always level admin)
    /// or a managed `Role::Admin` token. Managed tokens of any other role never match.
    fn verify_credential(&self, raw: &str, peer: SocketAddr) -> Option<AdminPrincipal> {
        let hash = sha256_hex(raw.as_bytes());
        if constant_time_eq(self.token_hash.as_bytes(), hash.as_bytes()) {
            return Some(AdminPrincipal {
                level: AdminLevel::Admin,
                token_id: CLI_ADMIN_TOKEN_ID.to_string(),
                token_name: "CLI --admin-token".to_string(),
            });
        }
        if raw.starts_with("mht_")
            && let Some(tokens) = &self.tokens
        {
            let ident = tokens.authenticate(Role::Admin, Some(raw), peer).ok()?;
            return Some(AdminPrincipal {
                level: ident.admin_level?,
                token_id: ident.token_id,
                token_name: ident.token_name,
            });
        }
        None
    }

    /// Strict `Host` header validation preventing DNS rebinding.
    pub fn check_host(&self, host_header: Option<&str>) -> bool {
        let Some(raw) = host_header else {
            return false;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.contains('@')
            || trimmed.contains('/')
            || trimmed.chars().any(char::is_whitespace)
        {
            return false;
        }
        self.allowed_hosts.contains(&trimmed.to_ascii_lowercase())
    }

    /// Validates `Origin` against `{expected_scheme}://{host}` when present.
    pub fn check_origin(
        &self,
        origin_header: Option<&str>,
        expected_scheme: &str,
        host: &str,
    ) -> bool {
        let Some(origin) = origin_header else {
            return true;
        };
        let expected = format!("{expected_scheme}://{host}");
        origin.trim().eq_ignore_ascii_case(&expected)
    }

    /// Checks login attempt rate limit and verifies the presented admin token.
    ///
    /// On success, resets the per-IP failure counter and returns `(session_id, csrf_token)`.
    pub fn login(
        &self,
        peer: SocketAddr,
        candidate_token: &str,
    ) -> Result<(String, String, AdminPrincipal), LoginError> {
        let peer_ip: IpAddr = peer.ip();
        let now = Instant::now();
        {
            let mut limits = self.rate_limits.lock().expect("rate limit lock poisoned");
            if let Some(entry) = limits.get_mut(&peer_ip) {
                if now.duration_since(entry.window_start) >= self.failure_window {
                    entry.window_start = now;
                    entry.failures = 0;
                } else if entry.failures >= self.max_failures {
                    return Err(LoginError::RateLimited);
                }
            }
        }

        let Some(principal) = self.verify_credential(candidate_token, peer) else {
            let mut limits = self.rate_limits.lock().expect("rate limit lock poisoned");
            let entry = limits.entry(peer_ip).or_insert(RateLimitEntry {
                window_start: now,
                failures: 0,
            });
            if now.duration_since(entry.window_start) >= self.failure_window {
                entry.window_start = now;
                entry.failures = 1;
            } else {
                entry.failures = entry.failures.saturating_add(1);
            }
            return Err(LoginError::InvalidToken);
        };

        {
            let mut limits = self.rate_limits.lock().expect("rate limit lock poisoned");
            limits.remove(&peer_ip);
        }

        let sid = random_hex_secure(32).map_err(|_| LoginError::InvalidToken)?;
        let csrf_token = random_hex_secure(16).map_err(|_| LoginError::InvalidToken)?;

        let mut sessions = self.sessions.lock().expect("sessions lock poisoned");
        prune_expired_sessions(&mut sessions, now);
        if sessions.len() >= MAX_ACTIVE_SESSIONS
            && let Some(oldest_key) = sessions
                .iter()
                .min_by_key(|(_, s)| s.last_seen)
                .map(|(k, _)| k.clone())
        {
            sessions.remove(&oldest_key);
        }

        let reauth_at = (!self.totp.is_enrolled(&principal.token_id)).then_some(now);
        sessions.insert(
            sid.clone(),
            AdminSession {
                csrf_token: csrf_token.clone(),
                principal: principal.clone(),
                created_at: now,
                last_seen: now,
                reauth_at,
                remember_step_up: false,
                sso_groups: None,
            },
        );

        Ok((sid, csrf_token, principal))
    }

    /// Opens a session for an identity-provider-verified user; returns the session id.
    pub fn sso_login(
        &self,
        principal: AdminPrincipal,
        groups: Vec<String>,
    ) -> anyhow::Result<String> {
        if !principal.token_id.starts_with(SSO_TOKEN_ID_PREFIX) {
            bail!("SSO principal ids must start with `{SSO_TOKEN_ID_PREFIX}`");
        }
        let sid = random_hex_secure(32)?;
        let csrf_token = random_hex_secure(16)?;
        let now = Instant::now();
        let mut sessions = self.sessions.lock().expect("sessions lock poisoned");
        prune_expired_sessions(&mut sessions, now);
        if sessions.len() >= MAX_ACTIVE_SESSIONS {
            bail!("too many active sessions");
        }
        let reauth_at = (!self.totp.is_enrolled(&principal.token_id)).then_some(now);
        sessions.insert(
            sid.clone(),
            AdminSession {
                csrf_token,
                principal,
                created_at: now,
                last_seen: now,
                reauth_at,
                remember_step_up: false,
                sso_groups: Some(groups),
            },
        );
        Ok(sid)
    }

    /// Names under which group bindings (R10) can refer to this caller.
    pub fn subjects(&self, identity: &AdminIdentity) -> Vec<String> {
        let p = &identity.principal;
        let mut out = vec![format!("user:{}", p.token_name)];
        if let Some(sub) = p.token_id.strip_prefix(SSO_TOKEN_ID_PREFIX) {
            out.push(format!("user:{sub}"));
        } else {
            out.push(format!("token:{}", p.token_id));
            out.push(format!("token:{}", p.token_name));
        }
        if let AuthKind::Cookie { sid, .. } = &identity.kind
            && let Some(session) = self
                .sessions
                .lock()
                .expect("sessions lock poisoned")
                .get(sid.as_str())
        {
            out.extend(
                session
                    .sso_groups
                    .iter()
                    .flatten()
                    .map(|g| format!("group:{g}")),
            );
        }
        out
    }

    /// Step-up re-authentication (F5):
    /// - Token cookie sessions (`sso_groups.is_none()`): verify `candidate_token` matches the
    ///   session's principal; when TOTP is enrolled for this subject, also require a valid
    ///   `totp_code` or single-use `recovery_code`.
    /// - SSO cookie sessions (`sso_groups.is_some()`): when TOTP is enrolled, verify a valid
    ///   `totp_code` or `recovery_code` without requiring a fleet token.
    /// - Rate limiting wraps both token and TOTP/recovery failures.
    /// - On success, refreshes `reauth_at` and clears `remember_step_up` if TOTP is enrolled.
    pub fn reauthenticate(
        &self,
        identity: &AdminIdentity,
        peer: SocketAddr,
        candidate_token: &str,
        totp_code: Option<&str>,
        recovery_code: Option<&str>,
    ) -> Result<(), ReauthError> {
        let AuthKind::Cookie { sid, .. } = &identity.kind else {
            return Err(ReauthError::NotASession);
        };
        let peer_ip = peer.ip();
        let now = Instant::now();

        let is_sso = {
            let sessions = self.sessions.lock().expect("sessions lock poisoned");
            sessions
                .get(sid.as_str())
                .map(|s| s.sso_groups.is_some())
                .unwrap_or_else(|| identity.principal.token_id.starts_with(SSO_TOKEN_ID_PREFIX))
        };
        let totp_enrolled = self.totp.is_enrolled(&identity.principal.token_id);
        let totp_clean = totp_code.map(str::trim).filter(|s| !s.is_empty());
        let recovery_clean = recovery_code.map(str::trim).filter(|s| !s.is_empty());

        if is_sso {
            if self.is_totp_rate_limited_at(peer_ip, now) || self.is_rate_limited(peer_ip, now) {
                return Err(ReauthError::RateLimited);
            }
            if !totp_enrolled {
                self.note_failure(peer_ip, now);
                return Err(ReauthError::InvalidToken);
            }
            if totp_clean.is_none() && recovery_clean.is_none() {
                return Err(ReauthError::TotpRequired);
            }
            if !self.totp.verify_code_or_recovery(
                &identity.principal.token_id,
                totp_clean,
                recovery_clean,
                now_unix(),
            ) {
                self.note_totp_failure_at(peer_ip, now);
                return Err(ReauthError::InvalidTotp);
            }
        } else {
            if self.is_rate_limited(peer_ip, now) {
                return Err(ReauthError::RateLimited);
            }
            if totp_enrolled && self.is_totp_rate_limited_at(peer_ip, now) {
                return Err(ReauthError::RateLimited);
            }
            let matches = self
                .verify_credential(candidate_token, peer)
                .is_some_and(|p| p.token_id == identity.principal.token_id);
            if !matches {
                self.note_failure(peer_ip, now);
                return Err(ReauthError::InvalidToken);
            }
            if totp_enrolled {
                if totp_clean.is_none() && recovery_clean.is_none() {
                    return Err(ReauthError::TotpRequired);
                }
                if !self.totp.verify_code_or_recovery(
                    &identity.principal.token_id,
                    totp_clean,
                    recovery_clean,
                    now_unix(),
                ) {
                    self.note_totp_failure_at(peer_ip, now);
                    return Err(ReauthError::InvalidTotp);
                }
            }
        }

        let mut sessions = self.sessions.lock().expect("sessions lock poisoned");
        let Some(session) = sessions.get_mut(sid.as_str()) else {
            return Err(ReauthError::SessionGone);
        };
        if session.principal.token_id != identity.principal.token_id {
            return Err(ReauthError::InvalidToken);
        }
        session.reauth_at = Some(now);
        if totp_enrolled {
            session.remember_step_up = false;
        }
        drop(sessions);
        if !is_sso {
            self.rate_limits
                .lock()
                .expect("rate limit lock poisoned")
                .remove(&peer_ip);
        }
        if totp_enrolled {
            self.clear_totp_failures(peer_ip);
        }
        Ok(())
    }

    /// Seconds left in the step-up window: bearer callers are always fresh (they present the
    /// token with every request); cookie sessions are fresh for [`STEP_UP_WINDOW`] after login
    /// (unless TOTP is enrolled) or [`Self::reauthenticate`]. `0` = step-up required.
    pub fn step_up_remaining(&self, identity: &AdminIdentity) -> u64 {
        let window = *self
            .step_up_window
            .read()
            .expect("step-up window lock poisoned");
        let Some(window) = window else {
            return SESSION_ABSOLUTE_TTL.as_secs();
        };
        match &identity.kind {
            AuthKind::Bearer => window.as_secs().max(1),
            AuthKind::Cookie { sid, .. } => {
                let sessions = self.sessions.lock().expect("sessions lock poisoned");
                sessions
                    .get(sid.as_str())
                    .map(|s| {
                        let left = if s.remember_step_up
                            && !self.totp.is_enrolled(&s.principal.token_id)
                        {
                            SESSION_ABSOLUTE_TTL.saturating_sub(s.created_at.elapsed())
                        } else {
                            match s.reauth_at {
                                Some(reauth_at) => window.saturating_sub(reauth_at.elapsed()),
                                None => Duration::ZERO,
                            }
                        };
                        // Round up so a still-fresh session never reports 0 seconds left.
                        left.as_secs() + u64::from(left.subsec_nanos() > 0)
                    })
                    .unwrap_or(0)
            }
        }
    }

    /// Whether `identity` may perform a step-up-protected action right now.
    pub fn is_step_up_fresh(&self, identity: &AdminIdentity) -> bool {
        self.step_up_remaining(identity) > 0
    }

    fn is_rate_limited(&self, ip: IpAddr, now: Instant) -> bool {
        let mut limits = self.rate_limits.lock().expect("rate limit lock poisoned");
        match limits.get_mut(&ip) {
            Some(entry) if now.duration_since(entry.window_start) >= self.failure_window => {
                entry.window_start = now;
                entry.failures = 0;
                false
            }
            Some(entry) => entry.failures >= self.max_failures,
            None => false,
        }
    }

    fn note_failure(&self, ip: IpAddr, now: Instant) {
        let mut limits = self.rate_limits.lock().expect("rate limit lock poisoned");
        let entry = limits.entry(ip).or_insert(RateLimitEntry {
            window_start: now,
            failures: 0,
        });
        if now.duration_since(entry.window_start) >= self.failure_window {
            entry.window_start = now;
            entry.failures = 1;
        } else {
            entry.failures = entry.failures.saturating_add(1);
        }
    }

    fn is_totp_rate_limited_at(&self, ip: IpAddr, now: Instant) -> bool {
        let mut limits = self
            .totp_rate_limits
            .lock()
            .expect("rate limit lock poisoned");
        if limits.len() > 10_000 {
            limits.retain(|_, e| now.duration_since(e.window_start) < self.failure_window);
        }
        match limits.get_mut(&ip) {
            Some(entry) if now.duration_since(entry.window_start) >= self.failure_window => {
                entry.window_start = now;
                entry.failures = 0;
                false
            }
            Some(entry) => entry.failures >= self.max_failures,
            None => false,
        }
    }

    fn note_totp_failure_at(&self, ip: IpAddr, now: Instant) {
        let mut limits = self
            .totp_rate_limits
            .lock()
            .expect("rate limit lock poisoned");
        if limits.len() > 10_000 {
            limits.retain(|_, e| now.duration_since(e.window_start) < self.failure_window);
        }
        let entry = limits.entry(ip).or_insert(RateLimitEntry {
            window_start: now,
            failures: 0,
        });
        if now.duration_since(entry.window_start) >= self.failure_window {
            entry.window_start = now;
            entry.failures = 1;
        } else {
            entry.failures = entry.failures.saturating_add(1);
        }
    }

    /// G8: whether the `(IP, token)` bearer key has exhausted its attempt budget. Old
    /// windows are reset lazily; the map is pruned when it grows very large.
    fn is_bearer_rate_limited(&self, key: &(IpAddr, String), now: Instant) -> bool {
        let mut limits = self
            .bearer_rate_limits
            .lock()
            .expect("rate limit lock poisoned");
        if limits.len() > 10_000 {
            limits.retain(|_, e| now.duration_since(e.window_start) < self.failure_window);
        }
        match limits.get_mut(key) {
            Some(entry) if now.duration_since(entry.window_start) >= self.failure_window => {
                entry.window_start = now;
                entry.failures = 0;
                false
            }
            Some(entry) => entry.failures >= self.max_failures,
            None => false,
        }
    }

    /// G8: records a failed bearer attempt for the `(IP, token)` key.
    fn note_bearer_failure(&self, key: &(IpAddr, String), now: Instant) {
        let mut limits = self
            .bearer_rate_limits
            .lock()
            .expect("rate limit lock poisoned");
        let entry = limits.entry(key.clone()).or_insert(RateLimitEntry {
            window_start: now,
            failures: 0,
        });
        if now.duration_since(entry.window_start) >= self.failure_window {
            entry.window_start = now;
            entry.failures = 1;
        } else {
            entry.failures = entry.failures.saturating_add(1);
        }
        // Also count the failure against the IP-wide budget (distinct-token rotation).
        let mut ip_limits = self
            .bearer_ip_failures
            .lock()
            .expect("rate limit lock poisoned");
        if ip_limits.len() > 10_000 {
            ip_limits.retain(|_, e| now.duration_since(e.window_start) < self.failure_window);
        }
        let ip_entry = ip_limits.entry(key.0).or_insert(RateLimitEntry {
            window_start: now,
            failures: 0,
        });
        if now.duration_since(ip_entry.window_start) >= self.failure_window {
            ip_entry.window_start = now;
            ip_entry.failures = 1;
        } else {
            ip_entry.failures = ip_entry.failures.saturating_add(1);
        }
    }

    /// G8: whether the IP-wide bearer failure budget (across distinct tokens) is exhausted.
    fn is_bearer_ip_limited(&self, ip: &IpAddr, now: Instant) -> bool {
        let mut limits = self
            .bearer_ip_failures
            .lock()
            .expect("rate limit lock poisoned");
        if limits.len() > 10_000 {
            limits.retain(|_, e| now.duration_since(e.window_start) < self.failure_window);
        }
        match limits.get_mut(ip) {
            Some(entry) if now.duration_since(entry.window_start) >= self.failure_window => {
                entry.window_start = now;
                entry.failures = 0;
                false
            }
            Some(entry) => entry.failures >= BEARER_IP_MAX_FAILURES,
            None => false,
        }
    }

    #[cfg(test)]
    fn backdate_reauth(&self, sid: &str, by: Duration) {
        let mut sessions = self.sessions.lock().expect("sessions lock poisoned");
        if let Some(s) = sessions.get_mut(sid) {
            s.reauth_at = s
                .reauth_at
                .map(|t| Instant::now().checked_sub(by).unwrap_or(t));
        }
    }

    /// Removes an active session by ID.
    pub fn logout(&self, sid: &str) {
        let mut sessions = self.sessions.lock().expect("sessions lock poisoned");
        sessions.remove(sid);
    }

    /// Returns the principal and CSRF token (cookie sessions only) for `/api/session` without
    /// issuing 401.
    pub fn session_status(
        &self,
        req: &HttpRequest,
        peer: SocketAddr,
    ) -> (Option<AdminPrincipal>, Option<String>) {
        if let Some(bearer) = extract_bearer_token(req) {
            return (self.verify_credential(bearer, peer), None);
        }

        if let Some(sid) = extract_session_cookie(req)
            && let Some((csrf, principal)) = self.touch_session(sid)
        {
            return (Some(principal), Some(csrf));
        }

        (None, None)
    }

    /// Authenticates an `/api/*` request via `Authorization: Bearer` or `Cookie: mh_admin=...`.
    ///
    /// Cookie-authenticated mutating requests (`POST`, `PUT`, `PATCH`, `DELETE`) MUST also
    /// supply a matching `Origin` header and valid `X-MH-CSRF` header.
    pub fn authenticate_request(
        &self,
        req: &HttpRequest,
        expected_scheme: &str,
        peer: SocketAddr,
    ) -> Result<AdminIdentity, AuthFailure> {
        let host = req.header("host").unwrap_or("");
        let is_mutating = !matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS");

        if let Some(bearer) = extract_bearer_token(req) {
            if !self.check_origin(req.header("origin"), expected_scheme, host) {
                return Err(AuthFailure::Forbidden("origin mismatch"));
            }
            // G8: bound bearer authentication attempts like the login rate limiter, so a
            // weak `--admin-token` cannot be brute-forced over the API. Two budgets:
            // per `(IP, token)` so unrelated/NAT'd clients stay independent, and per-IP
            // across distinct tokens so rotating candidate tokens cannot bypass it.
            let bearer_key = (peer.ip(), sha256_hex(bearer.as_bytes()));
            let now = Instant::now();
            if self.is_bearer_rate_limited(&bearer_key, now)
                || self.is_bearer_ip_limited(&peer.ip(), now)
            {
                return Err(AuthFailure::RateLimited);
            }
            return match self.verify_credential(bearer, peer) {
                Some(principal) => {
                    self.bearer_rate_limits
                        .lock()
                        .expect("rate limit lock poisoned")
                        .remove(&bearer_key);
                    self.bearer_ip_failures
                        .lock()
                        .expect("rate limit lock poisoned")
                        .remove(&peer.ip());
                    Ok(AdminIdentity {
                        kind: AuthKind::Bearer,
                        principal,
                    })
                }
                None => {
                    self.note_bearer_failure(&bearer_key, now);
                    Err(AuthFailure::Unauthorized("invalid bearer token"))
                }
            };
        }

        let Some(sid) = extract_session_cookie(req) else {
            return Err(AuthFailure::Unauthorized("authentication required"));
        };
        let Some((csrf_token, principal)) = self.touch_session(sid) else {
            return Err(AuthFailure::Unauthorized("session expired or invalid"));
        };

        if is_mutating {
            let Some(origin) = req.header("origin") else {
                return Err(AuthFailure::Forbidden("missing Origin header"));
            };
            if !self.check_origin(Some(origin), expected_scheme, host) {
                return Err(AuthFailure::Forbidden("invalid Origin header"));
            }
            let Some(presented_csrf) = req.header("x-mh-csrf") else {
                return Err(AuthFailure::Forbidden("missing X-MH-CSRF header"));
            };
            if !constant_time_eq(csrf_token.as_bytes(), presented_csrf.trim().as_bytes()) {
                return Err(AuthFailure::Forbidden("invalid X-MH-CSRF token"));
            }
        } else if !self.check_origin(req.header("origin"), expected_scheme, host) {
            return Err(AuthFailure::Forbidden("invalid Origin header"));
        }

        Ok(AdminIdentity {
            kind: AuthKind::Cookie {
                sid: sid.to_string(),
                csrf_token,
            },
            principal,
        })
    }

    /// Re-checks that a previously authenticated identity is still valid: the cookie session
    /// still exists (not logged out/expired) and any managed token behind it is still active.
    /// Used by long-lived SSE streams to close once their credential dies.
    pub fn identity_still_valid(&self, identity: &AdminIdentity) -> bool {
        match &identity.kind {
            AuthKind::Cookie { sid, .. } => self.touch_session(sid).is_some(),
            AuthKind::Bearer => self.is_token_id_active(&identity.principal.token_id),
        }
    }

    /// Like [`Self::identity_still_valid`] but does *not* refresh the cookie session's idle
    /// timer (G12): SSE keepalive pings must not keep an otherwise idle session alive
    /// forever. Cookie sessions expire on their idle TTL even while an SSE stream is open.
    pub fn identity_still_valid_without_touch(&self, identity: &AdminIdentity) -> bool {
        match &identity.kind {
            AuthKind::Cookie { sid, .. } => self.peek_session(sid).is_some(),
            AuthKind::Bearer => self.is_token_id_active(&identity.principal.token_id),
        }
    }

    /// Checks a cookie session's validity (existence, idle/absolute TTL, token liveness)
    /// without refreshing `last_seen`.
    fn peek_session(&self, sid: &str) -> Option<AdminPrincipal> {
        let now = Instant::now();
        let sessions = self.sessions.lock().expect("sessions lock poisoned");
        let session = sessions.get(sid)?;
        let token_dead = session.principal.token_id != CLI_ADMIN_TOKEN_ID
            && session.sso_groups.is_none()
            && self
                .tokens
                .as_ref()
                .is_none_or(|t| !t.is_token_active(&session.principal.token_id));
        if is_session_expired(session, now) || token_dead {
            return None;
        }
        Some(session.principal.clone())
    }

    /// Returns the active principal for cookie session `sid`, refreshing `last_seen`.
    pub fn session_principal(&self, sid: &str) -> Option<AdminPrincipal> {
        self.touch_session(sid).map(|(_, principal)| principal)
    }

    /// Returns `true` if `token_id` is the CLI `--admin-token` or an active managed admin token.
    pub fn is_token_id_active(&self, token_id: &str) -> bool {
        token_id == CLI_ADMIN_TOKEN_ID
            || self
                .tokens
                .as_ref()
                .is_some_and(|t| t.is_token_active(token_id))
    }

    fn touch_session(&self, sid: &str) -> Option<(String, AdminPrincipal)> {
        let now = Instant::now();
        let mut sessions = self.sessions.lock().expect("sessions lock poisoned");
        let session = sessions.get_mut(sid)?;
        // A session backed by a managed token dies with the token (frozen/revoked/expired).
        let token_dead = session.principal.token_id != CLI_ADMIN_TOKEN_ID
            && session.sso_groups.is_none()
            && self
                .tokens
                .as_ref()
                .is_none_or(|t| !t.is_token_active(&session.principal.token_id));
        if is_session_expired(session, now) || token_dead {
            sessions.remove(sid);
            return None;
        }
        session.last_seen = now;
        Some((session.csrf_token.clone(), session.principal.clone()))
    }
}

pub fn extract_session_cookie(req: &HttpRequest) -> Option<&str> {
    for cookie_hdr in req.headers_all("cookie") {
        for part in cookie_hdr.split(';') {
            let trimmed = part.trim();
            if let Some(val) = trimmed.strip_prefix(SESSION_COOKIE_NAME)
                && let Some(sid) = val.strip_prefix('=')
            {
                let sid_trimmed = sid.trim();
                if !sid_trimmed.is_empty() {
                    return Some(sid_trimmed);
                }
            }
        }
    }
    None
}

pub fn extract_bearer_token(req: &HttpRequest) -> Option<&str> {
    let auth = req.header("authorization")?.trim();
    let (scheme, token) = auth.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        let t = token.trim();
        if !t.is_empty() {
            return Some(t);
        }
    }
    None
}

fn is_session_expired(session: &AdminSession, now: Instant) -> bool {
    let absolute = if session.sso_groups.is_some() {
        SSO_SESSION_TTL
    } else {
        SESSION_ABSOLUTE_TTL
    };
    now.duration_since(session.created_at) >= absolute
        || now.duration_since(session.last_seen) >= SESSION_IDLE_TTL
}

fn prune_expired_sessions(sessions: &mut HashMap<String, AdminSession>, now: Instant) {
    sessions.retain(|_, s| !is_session_expired(s, now));
}

fn build_allowed_hosts(
    bound_addr: SocketAddr,
    configured_listen: &str,
    extra_hosts: &[String],
) -> HashSet<String> {
    let mut set = HashSet::new();
    let port = bound_addr.port();

    set.insert(bound_addr.to_string().to_ascii_lowercase());
    let cfg_trimmed = configured_listen.trim().to_ascii_lowercase();
    if !cfg_trimmed.is_empty() && !cfg_trimmed.ends_with(":0") {
        set.insert(cfg_trimmed);
    }

    if bound_addr.ip().is_loopback() {
        set.insert(format!("127.0.0.1:{port}"));
        set.insert(format!("localhost:{port}"));
        set.insert(format!("[::1]:{port}"));
    }

    for raw in extra_hosts {
        let h = raw.trim().to_ascii_lowercase();
        if h.is_empty() {
            continue;
        }
        set.insert(h.clone());
        let has_port = if h.starts_with('[') {
            h.contains("]:")
        } else {
            h.contains(':')
        };
        if !has_port {
            set.insert(format!("{h}:{port}"));
        }
    }

    set
}

fn sha256_hex(data: &[u8]) -> String {
    let d = digest(&SHA256, data);
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 50000);

    fn make_req(method: &str, path: &str, headers: Vec<(&str, &str)>) -> HttpRequest {
        HttpRequest {
            method: method.to_string(),
            raw_target: path.to_string(),
            path: path.to_string(),
            query: None,
            version: "HTTP/1.1".to_string(),
            headers: headers
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Vec::new(),
        }
    }

    #[test]
    fn host_and_origin_allowlist_matrix() {
        let bound: SocketAddr = "127.0.0.1:7879".parse().unwrap();
        let (auth, gen_tok) = AdminAuth::new(
            bound,
            "127.0.0.1:7879",
            None,
            &["admin.internal".to_string(), "ops.example:8443".to_string()],
        )
        .unwrap();
        assert_eq!(gen_tok.unwrap().len(), 48);

        assert!(auth.check_host(Some("127.0.0.1:7879")));
        assert!(auth.check_host(Some("localhost:7879")));
        assert!(auth.check_host(Some("LOCALHOST:7879")));
        assert!(auth.check_host(Some("[::1]:7879")));
        assert!(auth.check_host(Some("admin.internal")));
        assert!(auth.check_host(Some("admin.internal:7879")));
        assert!(auth.check_host(Some("ops.example:8443")));

        assert!(!auth.check_host(None));
        assert!(!auth.check_host(Some("")));
        assert!(!auth.check_host(Some("evil.com:7879")));
        assert!(!auth.check_host(Some("127.0.0.1:9999")));
        assert!(!auth.check_host(Some("ops.example:7879")));
        assert!(!auth.check_host(Some("user@127.0.0.1:7879")));

        assert!(auth.check_origin(Some("http://127.0.0.1:7879"), "http", "127.0.0.1:7879"));
        assert!(auth.check_origin(Some("HTTPS://LOCALHOST:7879"), "https", "localhost:7879"));
        assert!(!auth.check_origin(Some("http://evil.com"), "http", "127.0.0.1:7879"));
        assert!(!auth.check_origin(Some("https://127.0.0.1:7879"), "http", "127.0.0.1:7879"));
        assert!(auth.check_origin(None, "http", "127.0.0.1:7879"));
    }

    #[test]
    fn non_loopback_host_does_not_auto_allow_localhost() {
        let bound: SocketAddr = "10.0.0.5:7879".parse().unwrap();
        let (auth, _) = AdminAuth::new(bound, "10.0.0.5:7879", Some("secret"), &[]).unwrap();
        assert!(auth.check_host(Some("10.0.0.5:7879")));
        assert!(!auth.check_host(Some("localhost:7879")));
        assert!(!auth.check_host(Some("127.0.0.1:7879")));
    }

    #[test]
    fn cookie_csrf_and_bearer_auth_rules() {
        let bound: SocketAddr = "127.0.0.1:7879".parse().unwrap();
        let (auth, _) =
            AdminAuth::new(bound, "127.0.0.1:7879", Some("top-secret-token"), &[]).unwrap();
        let ip: SocketAddr = "127.0.0.1:50000".parse().unwrap();

        let (sid, csrf, _) = auth.login(ip, "top-secret-token").unwrap();
        let cookie_val = format!("mh_admin={sid}");

        // GET with cookie succeeds without CSRF.
        let get_req = make_req(
            "GET",
            "/api/overview",
            vec![("Host", "127.0.0.1:7879"), ("Cookie", &cookie_val)],
        );
        assert!(matches!(
            auth.authenticate_request(&get_req, "http", PEER),
            Ok(AdminIdentity {
                kind: AuthKind::Cookie { .. },
                ..
            })
        ));

        // POST with cookie missing Origin -> 403.
        let post_no_origin = make_req(
            "POST",
            "/api/tokens",
            vec![
                ("Host", "127.0.0.1:7879"),
                ("Cookie", &cookie_val),
                ("X-MH-CSRF", &csrf),
            ],
        );
        assert_eq!(
            auth.authenticate_request(&post_no_origin, "http", PEER)
                .unwrap_err(),
            AuthFailure::Forbidden("missing Origin header")
        );

        // POST with cookie missing CSRF -> 403.
        let post_no_csrf = make_req(
            "POST",
            "/api/tokens",
            vec![
                ("Host", "127.0.0.1:7879"),
                ("Cookie", &cookie_val),
                ("Origin", "http://127.0.0.1:7879"),
            ],
        );
        assert_eq!(
            auth.authenticate_request(&post_no_csrf, "http", PEER)
                .unwrap_err(),
            AuthFailure::Forbidden("missing X-MH-CSRF header")
        );

        // POST with cookie + wrong CSRF -> 403.
        let post_bad_csrf = make_req(
            "POST",
            "/api/tokens",
            vec![
                ("Host", "127.0.0.1:7879"),
                ("Cookie", &cookie_val),
                ("Origin", "http://127.0.0.1:7879"),
                ("X-MH-CSRF", "wrong"),
            ],
        );
        assert_eq!(
            auth.authenticate_request(&post_bad_csrf, "http", PEER)
                .unwrap_err(),
            AuthFailure::Forbidden("invalid X-MH-CSRF token")
        );

        // POST with cookie + valid Origin + valid CSRF -> Ok.
        let post_ok = make_req(
            "POST",
            "/api/tokens",
            vec![
                ("Host", "127.0.0.1:7879"),
                ("Cookie", &cookie_val),
                ("Origin", "http://127.0.0.1:7879"),
                ("X-MH-CSRF", &csrf),
            ],
        );
        assert!(matches!(
            auth.authenticate_request(&post_ok, "http", PEER),
            Ok(AdminIdentity {
                kind: AuthKind::Cookie { .. },
                ..
            })
        ));

        // POST with Bearer -> CSRF exempt.
        let post_bearer = make_req(
            "POST",
            "/api/tokens",
            vec![
                ("Host", "127.0.0.1:7879"),
                ("Authorization", "Bearer top-secret-token"),
            ],
        );
        let ident = auth
            .authenticate_request(&post_bearer, "http", PEER)
            .unwrap();
        assert_eq!(ident.kind, AuthKind::Bearer);
        assert_eq!(ident.principal.level, AdminLevel::Admin);
        assert_eq!(ident.principal.token_id, CLI_ADMIN_TOKEN_ID);

        // Logout invalidates cookie.
        auth.logout(&sid);
        assert!(matches!(
            auth.authenticate_request(&get_req, "http", PEER)
                .unwrap_err(),
            AuthFailure::Unauthorized(_)
        ));
    }

    #[test]
    fn rate_limits_sixth_failed_login_attempt() {
        let bound: SocketAddr = "127.0.0.1:7879".parse().unwrap();
        let (auth, _) =
            AdminAuth::new(bound, "127.0.0.1:7879", Some("correct-token"), &[]).unwrap();
        let ip: SocketAddr = "192.0.2.42:50000".parse().unwrap();

        for _ in 0..5 {
            assert_eq!(
                auth.login(ip, "wrong").unwrap_err(),
                LoginError::InvalidToken
            );
        }
        assert_eq!(
            auth.login(ip, "wrong").unwrap_err(),
            LoginError::RateLimited
        );
        assert_eq!(
            auth.login(ip, "correct-token").unwrap_err(),
            LoginError::RateLimited
        );

        // Different IP is unaffected.
        let other_ip: SocketAddr = "192.0.2.43:50000".parse().unwrap();
        assert!(auth.login(other_ip, "correct-token").is_ok());
    }

    #[test]
    fn bearer_attempts_are_rate_limited_per_ip_and_token_g8() {
        let bound: SocketAddr = "127.0.0.1:7879".parse().unwrap();
        let (auth, _) =
            AdminAuth::new(bound, "127.0.0.1:7879", Some("correct-token"), &[]).unwrap();
        let ip: SocketAddr = "192.0.2.44:50000".parse().unwrap();

        let req_with = |token: &str| {
            make_req(
                "GET",
                "/api/overview",
                vec![
                    ("Host", "127.0.0.1:7879"),
                    ("Authorization", &format!("Bearer {token}")),
                ],
            )
        };

        // Five wrong attempts with the same token succeed in reaching "unauthorized"...
        for _ in 0..RATE_LIMIT_MAX_ATTEMPTS {
            assert_eq!(
                auth.authenticate_request(&req_with("wrong"), "http", ip)
                    .unwrap_err(),
                AuthFailure::Unauthorized("invalid bearer token")
            );
        }
        // ...the sixth is rate limited (per (IP, token) budget).
        assert_eq!(
            auth.authenticate_request(&req_with("wrong"), "http", ip)
                .unwrap_err(),
            AuthFailure::RateLimited
        );

        // The correct token has its own budget and works right away.
        assert!(
            auth.authenticate_request(&req_with("correct-token"), "http", ip)
                .is_ok()
        );

        // Another wrong token from the same IP has its own fresh budget.
        assert_eq!(
            auth.authenticate_request(&req_with("also-wrong"), "http", ip)
                .unwrap_err(),
            AuthFailure::Unauthorized("invalid bearer token")
        );

        // A different IP is unaffected for the same token.
        let other_ip: SocketAddr = "192.0.2.45:50000".parse().unwrap();
        assert!(
            auth.authenticate_request(&req_with("correct-token"), "http", other_ip)
                .is_ok()
        );

        // Success clears the budget again for that key.
        assert!(
            auth.authenticate_request(&req_with("correct-token"), "http", other_ip)
                .is_ok()
        );
    }

    #[test]
    fn bearer_token_rotation_is_bounded_per_ip_g8() {
        let bound: SocketAddr = "127.0.0.1:7879".parse().unwrap();
        let (auth, _) = AdminAuth::new(bound, "127.0.0.1:7879", Some("cli-secret"), &[]).unwrap();
        let ip: SocketAddr = "192.0.2.77:50001".parse().unwrap();
        let make_req = |token: String| {
            make_req(
                "GET",
                "/api/overview",
                vec![
                    ("Host", "127.0.0.1:7879"),
                    ("Authorization", &format!("Bearer {token}")),
                ],
            )
        };

        // Rotating *distinct* wrong tokens gives every (IP, token) key a fresh budget,
        // but the IP-wide budget still bounds the brute force.
        for i in 0..BEARER_IP_MAX_FAILURES {
            assert_eq!(
                auth.authenticate_request(&make_req(format!("guess-{i}")), "http", ip)
                    .unwrap_err(),
                AuthFailure::Unauthorized("invalid bearer token"),
                "attempt {i} should not be rate limited yet"
            );
        }
        // The next attempt (fresh token or not) is rate limited by the IP budget.
        assert_eq!(
            auth.authenticate_request(&make_req("one-more-guess".into()), "http", ip)
                .unwrap_err(),
            AuthFailure::RateLimited
        );
        // Even the *correct* token is refused while the IP budget is exhausted.
        assert_eq!(
            auth.authenticate_request(&make_req("cli-secret".into()), "http", ip)
                .unwrap_err(),
            AuthFailure::RateLimited
        );
        // A different IP is unaffected.
        let other_ip: SocketAddr = "192.0.2.78:50002".parse().unwrap();
        assert!(
            auth.authenticate_request(&make_req("cli-secret".into()), "http", other_ip)
                .is_ok()
        );
    }

    #[test]
    fn sse_revalidation_does_not_refresh_idle_timer_g12() {
        let bound: SocketAddr = "127.0.0.1:7879".parse().unwrap();
        let (auth, _) = AdminAuth::new(bound, "127.0.0.1:7879", Some("cli-secret"), &[]).unwrap();
        let (sid, csrf, principal) = auth.login(PEER, "cli-secret").unwrap();
        let ident = AdminIdentity {
            kind: AuthKind::Cookie {
                sid: sid.clone(),
                csrf_token: csrf,
            },
            principal,
        };

        // Backdate `last_seen` to 1s before the idle TTL.
        let stale_seen = Instant::now() - (SESSION_IDLE_TTL - Duration::from_secs(1));
        auth.sessions
            .lock()
            .unwrap()
            .get_mut(&sid)
            .unwrap()
            .last_seen = stale_seen;

        // The no-touch check (used by SSE keepalive loops) must NOT refresh the timer.
        assert!(auth.identity_still_valid_without_touch(&ident));
        assert_eq!(
            auth.sessions.lock().unwrap().get(&sid).unwrap().last_seen,
            stale_seen
        );

        // The interactive check still refreshes it (regular API requests keep sessions alive).
        assert!(auth.identity_still_valid(&ident));
        assert!(
            auth.sessions.lock().unwrap().get(&sid).unwrap().last_seen > stale_seen,
            "identity_still_valid must refresh last_seen"
        );
    }

    #[test]
    fn step_up_reauth_window_principal_binding_and_rate_limit() {
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let (auth, _) = AdminAuth::new(addr, "127.0.0.1:8080", Some("cli-secret"), &[]).unwrap();
        let (sid, csrf, principal) = auth.login(PEER, "cli-secret").unwrap();
        let ident = AdminIdentity {
            kind: AuthKind::Cookie {
                sid: sid.clone(),
                csrf_token: csrf,
            },
            principal,
        };
        // Fresh right after login.
        assert!(auth.is_step_up_fresh(&ident));
        auth.backdate_reauth(&sid, STEP_UP_WINDOW + Duration::from_secs(1));
        assert!(!auth.is_step_up_fresh(&ident));
        assert_eq!(auth.step_up_remaining(&ident), 0);

        // Wrong token fails and does not refresh.
        assert_eq!(
            auth.reauthenticate(&ident, PEER, "wrong", None, None),
            Err(ReauthError::InvalidToken)
        );
        assert!(!auth.is_step_up_fresh(&ident));
        // Correct token refreshes.
        auth.reauthenticate(&ident, PEER, "cli-secret", None, None)
            .unwrap();
        assert!(auth.is_step_up_fresh(&ident));

        // Bearer is always fresh and cannot "reauth".
        let bearer = AdminIdentity {
            kind: AuthKind::Bearer,
            principal: ident.principal.clone(),
        };
        assert!(auth.is_step_up_fresh(&bearer));
        assert_eq!(
            auth.reauthenticate(&bearer, PEER, "cli-secret", None, None),
            Err(ReauthError::NotASession)
        );

        // Logged-out session: gone, and no longer fresh.
        auth.logout(&sid);
        assert!(!auth.is_step_up_fresh(&ident));
        assert_eq!(
            auth.reauthenticate(&ident, PEER, "cli-secret", None, None),
            Err(ReauthError::SessionGone)
        );

        // Failures are rate limited per IP (shared with login).
        let other: SocketAddr = "10.0.0.9:1".parse().unwrap();
        for _ in 0..RATE_LIMIT_MAX_ATTEMPTS {
            let _ = auth.reauthenticate(&ident, other, "nope", None, None);
        }
        assert_eq!(
            auth.reauthenticate(&ident, other, "cli-secret", None, None),
            Err(ReauthError::RateLimited)
        );
        assert_eq!(
            auth.login(other, "cli-secret"),
            Err(LoginError::RateLimited)
        );
    }

    #[test]
    fn fresh_login_and_sso_login_require_totp_step_up_when_enrolled() {
        use crate::admin::totp::{base32_decode, totp_at_step};

        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let (auth, _) = AdminAuth::new(addr, "127.0.0.1:8080", Some("cli-secret"), &[]).unwrap();
        let now = now_unix();

        // Enroll TOTP for cli:admin and oidc:alice.
        let cli_enroll = auth
            .totp()
            .start_enroll(CLI_ADMIN_TOKEN_ID, "cli", now)
            .unwrap();
        let cli_secret = base32_decode(&cli_enroll.secret_b32).unwrap();
        let cli_confirm = totp_at_step(&cli_secret, (now / 30) - 1);
        auth.totp()
            .confirm_enroll(CLI_ADMIN_TOKEN_ID, &cli_confirm, now)
            .unwrap();

        let sso_sub = "oidc:alice";
        let sso_enroll = auth.totp().start_enroll(sso_sub, "alice", now).unwrap();
        let sso_secret = base32_decode(&sso_enroll.secret_b32).unwrap();
        let sso_confirm = totp_at_step(&sso_secret, (now / 30) - 1);
        auth.totp()
            .confirm_enroll(sso_sub, &sso_confirm, now)
            .unwrap();

        // Fresh token login does NOT grant step-up freshness when TOTP is enrolled.
        let (sid, csrf, principal) = auth.login(PEER, "cli-secret").unwrap();
        let ident = AdminIdentity {
            kind: AuthKind::Cookie {
                sid,
                csrf_token: csrf,
            },
            principal,
        };
        assert!(!auth.is_step_up_fresh(&ident));
        assert_eq!(auth.step_up_remaining(&ident), 0);

        // Step-up succeeds once TOTP is verified via reauthenticate.
        let cli_code = totp_at_step(&cli_secret, now_unix() / 30);
        auth.reauthenticate(&ident, PEER, "cli-secret", Some(&cli_code), None)
            .unwrap();
        assert!(auth.is_step_up_fresh(&ident));

        // Fresh SSO login also does NOT grant step-up freshness when TOTP is enrolled.
        let sso_principal = AdminPrincipal {
            level: AdminLevel::Admin,
            token_id: sso_sub.to_string(),
            token_name: "alice@example.com".to_string(),
        };
        let sso_sid = auth
            .sso_login(sso_principal.clone(), vec!["admins".to_string()])
            .unwrap();
        let sso_ident = AdminIdentity {
            kind: AuthKind::Cookie {
                sid: sso_sid,
                csrf_token: String::new(),
            },
            principal: sso_principal,
        };
        assert!(!auth.is_step_up_fresh(&sso_ident));
        assert_eq!(auth.step_up_remaining(&sso_ident), 0);

        let sso_code = totp_at_step(&sso_secret, now_unix() / 30);
        auth.reauthenticate(&sso_ident, PEER, "", Some(&sso_code), None)
            .unwrap();
        assert!(auth.is_step_up_fresh(&sso_ident));
    }

    #[test]
    fn login_success_does_not_clear_totp_rate_limit() {
        use crate::admin::totp::{base32_decode, totp_at_step};

        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let (auth, _) = AdminAuth::new(addr, "127.0.0.1:8080", Some("cli-secret"), &[]).unwrap();
        let now = now_unix();
        let enroll = auth
            .totp()
            .start_enroll(CLI_ADMIN_TOKEN_ID, "cli", now)
            .unwrap();
        let secret = base32_decode(&enroll.secret_b32).unwrap();
        let confirm = totp_at_step(&secret, (now / 30) - 1);
        auth.totp()
            .confirm_enroll(CLI_ADMIN_TOKEN_ID, &confirm, now)
            .unwrap();

        let attacker: SocketAddr = "198.51.100.7:44444".parse().unwrap();
        let (sid, csrf, principal) = auth.login(attacker, "cli-secret").unwrap();
        let ident = AdminIdentity {
            kind: AuthKind::Cookie {
                sid,
                csrf_token: csrf,
            },
            principal,
        };

        let valid = totp_at_step(&secret, now_unix() / 30);
        let wrong = if valid == "000000" {
            "111111"
        } else {
            "000000"
        };
        for _ in 0..RATE_LIMIT_MAX_ATTEMPTS {
            assert_eq!(
                auth.reauthenticate(&ident, attacker, "cli-secret", Some(wrong), None),
                Err(ReauthError::InvalidTotp)
            );
        }
        assert!(auth.is_totp_rate_limited(attacker.ip()));

        // A valid token login from the same IP must NOT clear the TOTP rate limit.
        assert!(auth.login(attacker, "cli-secret").is_ok());
        assert!(auth.is_totp_rate_limited(attacker.ip()));
        assert_eq!(
            auth.reauthenticate(&ident, attacker, "cli-secret", Some(&valid), None),
            Err(ReauthError::RateLimited)
        );
    }

    #[test]
    fn concurrent_session_loses_remember_step_up_when_totp_enrolled() {
        use crate::admin::totp::{base32_decode, totp_at_step};

        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let (auth, _) = AdminAuth::new(addr, "127.0.0.1:8080", Some("cli-secret"), &[]).unwrap();

        let (sid1, csrf1, p1) = auth.login(PEER, "cli-secret").unwrap();
        let ident1 = AdminIdentity {
            kind: AuthKind::Cookie {
                sid: sid1.clone(),
                csrf_token: csrf1,
            },
            principal: p1,
        };
        let (sid2, csrf2, p2) = auth.login(PEER, "cli-secret").unwrap();
        let ident2 = AdminIdentity {
            kind: AuthKind::Cookie {
                sid: sid2.clone(),
                csrf_token: csrf2,
            },
            principal: p2,
        };

        // Session 1 enables remember_step_up and stays fresh even after reauth_at expires.
        assert!(auth.remember_step_up(&ident1));
        auth.backdate_reauth(&sid1, STEP_UP_WINDOW + Duration::from_secs(10));
        assert!(auth.is_step_up_fresh(&ident1));

        // Session 2 enrolls and confirms TOTP.
        let now = now_unix();
        let enroll = auth
            .totp()
            .start_enroll(CLI_ADMIN_TOKEN_ID, "cli", now)
            .unwrap();
        let secret = base32_decode(&enroll.secret_b32).unwrap();
        let confirm = totp_at_step(&secret, now / 30);
        auth.totp()
            .confirm_enroll(CLI_ADMIN_TOKEN_ID, &confirm, now)
            .unwrap();

        // Even before refresh_reauth runs, step_up_remaining ignores remember_step_up when enrolled.
        assert!(!auth.is_step_up_fresh(&ident1));
        assert_eq!(auth.step_up_remaining(&ident1), 0);

        // And refresh_reauth clears remember_step_up & reauth_at on concurrent sessions while
        // keeping the confirming session fresh.
        auth.refresh_reauth(&ident2);
        assert!(auth.is_step_up_fresh(&ident2));
        assert!(!auth.is_step_up_fresh(&ident1));
        let sessions = auth.sessions.lock().unwrap();
        assert!(!sessions.get(&sid1).unwrap().remember_step_up);
        assert!(sessions.get(&sid1).unwrap().reauth_at.is_none());
        assert!(!sessions.get(&sid2).unwrap().remember_step_up);
        assert!(sessions.get(&sid2).unwrap().reauth_at.is_some());
    }
}
