use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::bail;
use ring::digest::{SHA256, digest};

use crate::admin::http::HttpRequest;
use crate::fleet::proto::{constant_time_eq, random_hex_secure};
use crate::fleet::tokens::{AdminLevel, Role, TokenStore};

const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const RATE_LIMIT_MAX_ATTEMPTS: u32 = 5;
/// G8: IP-wide bearer failure budget across distinct tokens per window. Higher than the
/// per-token budget so NAT'd clients with correct tokens are not locked out, while token
/// rotation still cannot bypass the limiter.
const BEARER_IP_MAX_FAILURES: u32 = 100;

#[derive(Debug, Clone, Copy)]
struct RateLimitEntry {
    window_start: Instant,
    failures: u32,
}

/// Synthetic token id of the `--admin-token` credential.
pub const CLI_ADMIN_TOKEN_ID: &str = "cli:admin";

/// Who is behind an authenticated admin request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminPrincipal {
    pub level: AdminLevel,
    pub token_id: String,
    pub token_name: String,
}

/// An authenticated admin request: the caller's principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminIdentity {
    pub principal: AdminPrincipal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    Unauthorized(&'static str),
    Forbidden(&'static str),
    RateLimited,
}

pub struct AdminAuth {
    token_hash: String,
    /// Managed admin tokens (`Role::Admin`); `None` = only `--admin-token`.
    tokens: Option<Arc<TokenStore>>,
    allowed_hosts: HashSet<String>,
    /// Per-`(IP, token hash)` failure counters for `Authorization: Bearer` attempts (G8),
    /// so brute-forcing a weak `--admin-token` via the API is bounded.
    bearer_rate_limits: Mutex<HashMap<(IpAddr, String), RateLimitEntry>>,
    /// Per-IP aggregate failure counter across *distinct* bearer tokens (G8): rotating
    /// candidate tokens gives each `(IP, token)` key a fresh budget, so the per-IP budget
    /// is what actually bounds a brute force. The higher threshold keeps NAT'd
    /// clients with correct tokens working.
    bearer_ip_failures: Mutex<HashMap<IpAddr, RateLimitEntry>>,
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
                allowed_hosts,
                bearer_rate_limits: Mutex::new(HashMap::new()),
                bearer_ip_failures: Mutex::new(HashMap::new()),
                max_failures: RATE_LIMIT_MAX_ATTEMPTS,
                failure_window: RATE_LIMIT_WINDOW,
            },
            generated,
        ))
    }

    /// Failed-authentication budget per IP, credential and window.
    pub fn with_rate_limit(mut self, max_failures: u32, window: Duration) -> Self {
        self.max_failures = max_failures.max(1);
        self.failure_window = window;
        self
    }

    /// Attaches the store for managed admin credentials.
    pub fn with_tokens(mut self, tokens: Arc<TokenStore>) -> Self {
        self.tokens = Some(tokens);
        self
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

    /// Names under which group bindings (R10) can refer to this bearer principal.
    pub fn subjects(&self, identity: &AdminIdentity) -> Vec<String> {
        let p = &identity.principal;
        vec![
            format!("user:{}", p.token_name),
            format!("token:{}", p.token_id),
            format!("token:{}", p.token_name),
        ]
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

    /// Authenticates an admin request via `Authorization: Bearer`.
    pub fn authenticate_request(
        &self,
        req: &HttpRequest,
        expected_scheme: &str,
        peer: SocketAddr,
    ) -> Result<AdminIdentity, AuthFailure> {
        let host = req.header("host").unwrap_or("");
        let bearer =
            extract_bearer_token(req).ok_or(AuthFailure::Unauthorized("missing bearer token"))?;
        if !self.check_origin(req.header("origin"), expected_scheme, host) {
            return Err(AuthFailure::Forbidden("origin mismatch"));
        }
        // G8: two budgets bound bearer authentication attempts:
        // per `(IP, token)` so unrelated/NAT'd clients stay independent, and per-IP
        // across distinct tokens so rotating candidate tokens cannot bypass it.
        let bearer_key = (peer.ip(), sha256_hex(bearer.as_bytes()));
        let now = Instant::now();
        if self.is_bearer_rate_limited(&bearer_key, now)
            || self.is_bearer_ip_limited(&peer.ip(), now)
        {
            return Err(AuthFailure::RateLimited);
        }
        match self.verify_credential(bearer, peer) {
            Some(principal) => {
                self.bearer_rate_limits
                    .lock()
                    .expect("rate limit lock poisoned")
                    .remove(&bearer_key);
                self.bearer_ip_failures
                    .lock()
                    .expect("rate limit lock poisoned")
                    .remove(&peer.ip());
                Ok(AdminIdentity { principal })
            }
            None => {
                self.note_bearer_failure(&bearer_key, now);
                Err(AuthFailure::Unauthorized("invalid bearer token"))
            }
        }
    }

    /// Checks the credential for an already authenticated SSE stream.
    pub fn identity_still_valid(&self, identity: &AdminIdentity) -> bool {
        self.is_token_id_active(&identity.principal.token_id)
    }

    /// Returns `true` if `token_id` is the CLI `--admin-token` or an active managed admin token.
    pub fn is_token_id_active(&self, token_id: &str) -> bool {
        token_id == CLI_ADMIN_TOKEN_ID
            || self
                .tokens
                .as_ref()
                .is_some_and(|t| t.is_token_active(token_id))
    }
}

fn extract_bearer_token(req: &HttpRequest) -> Option<&str> {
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
    fn bearer_authenticates_mutations_and_validates_optional_origin() {
        let bound = "127.0.0.1:7879".parse().unwrap();
        let (auth, _) =
            AdminAuth::new(bound, "127.0.0.1:7879", Some("top-secret-token"), &[]).unwrap();

        let mut req = make_req(
            "POST",
            "/api/tokens",
            vec![
                ("Host", "127.0.0.1:7879"),
                ("Authorization", "Bearer top-secret-token"),
            ],
        );
        let identity = auth.authenticate_request(&req, "http", PEER).unwrap();
        assert_eq!(identity.principal.level, AdminLevel::Admin);
        assert_eq!(identity.principal.token_id, CLI_ADMIN_TOKEN_ID);

        req.headers
            .push(("Origin".into(), "http://other.example".into()));
        assert_eq!(
            auth.authenticate_request(&req, "http", PEER),
            Err(AuthFailure::Forbidden("origin mismatch"))
        );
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
}
