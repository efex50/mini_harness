//! R11: OIDC Authorization Code + PKCE single sign-on, and the device ↔ user mapping.
//!
//! The id_token is accepted only straight from the token endpoint over validated TLS, which
//! OIDC Core §3.1.3.7 allows instead of checking its signature; `iss`, `aud`, `exp` and
//! `nonce` are still verified. Never feed [`validate_claims`] a token from any other source.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fleet::httpc::{self, Url};
use crate::fleet::proto::{b64_decode, b64_encode, constant_time_eq};
use crate::fleet::store_util;
use crate::fleet::tokens::AdminLevel;

const FLOW_TTL_SECS: u64 = 600;
const MAX_FLOWS: usize = 1000;
const CLOCK_SKEW_SECS: u64 = 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    /// `https://<panel>/auth/oidc/callback`.
    pub redirect_uri: String,
    #[serde(default = "default_scopes")]
    pub scopes: Vec<String>,
    #[serde(default = "default_group_claim")]
    pub group_claim: String,
    /// IdP group -> panel role. Users matching no group are refused.
    #[serde(default)]
    pub group_role_map: HashMap<String, AdminLevel>,
    /// Optional custom PEM CA bundle for private/self-hosted IdPs.
    #[serde(default)]
    pub ca_cert: Option<PathBuf>,
}

fn default_scopes() -> Vec<String> {
    ["openid", "profile", "email"].map(String::from).to_vec()
}

fn default_group_claim() -> String {
    "groups".to_string()
}

impl OidcConfig {
    /// Reads `path` (`oidc.json` next to the token store); `None` when SSO is not configured.
    pub fn load(path: Option<&std::path::Path>) -> anyhow::Result<Option<Self>> {
        let cfg: Option<OidcConfig> = store_util::load(path)?;
        if let Some(c) = &cfg {
            c.validate()
                .map_err(|e| anyhow::anyhow!("oidc.json: {e}"))?;
        }
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        let issuer = Url::parse(&self.issuer).map_err(|e| format!("issuer: {e}"))?;
        if !issuer.https {
            return Err("issuer must be https".to_string());
        }
        let redirect = Url::parse(&self.redirect_uri).map_err(|e| format!("redirect_uri: {e}"))?;
        let loopback = matches!(redirect.host.as_str(), "localhost" | "127.0.0.1" | "::1");
        if !redirect.https && !loopback {
            return Err("redirect_uri must be https (or loopback)".to_string());
        }
        if self.client_id.is_empty() {
            return Err("client_id is required".to_string());
        }
        Ok(())
    }
}

fn b64url(data: &[u8]) -> String {
    b64_encode(data)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    b64_decode(&s.replace('-', "+").replace('_', "/"))
}

fn random_b64url() -> anyhow::Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut buf = [0u8; 32];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("CSPRNG failed"))?;
    Ok(b64url(&buf))
}

/// RFC 7636 S256 challenge.
pub fn pkce_challenge(verifier: &str) -> String {
    b64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref())
}

fn url_encode(s: &str) -> String {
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

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

#[derive(Debug, Clone)]
pub struct Flow {
    pub verifier: String,
    pub nonce: String,
    created: u64,
}

/// Outstanding login attempts keyed by `state`.
#[derive(Default)]
pub struct FlowStore(Mutex<HashMap<String, Flow>>);

impl FlowStore {
    /// Returns `(state, authorization URL)`.
    pub fn begin(
        &self,
        cfg: &OidcConfig,
        authorization_endpoint: &str,
        now: u64,
    ) -> anyhow::Result<(String, String)> {
        let state = random_b64url()?;
        let flow = Flow {
            verifier: random_b64url()?,
            nonce: random_b64url()?,
            created: now,
        };
        let sep = if authorization_endpoint.contains('?') {
            '&'
        } else {
            '?'
        };
        // `prompt=login`: a new panel session is a fresh step-up, so re-prompt the user.
        let url = format!(
            "{authorization_endpoint}{sep}{}",
            form(&[
                ("response_type", "code"),
                ("client_id", &cfg.client_id),
                ("redirect_uri", &cfg.redirect_uri),
                ("scope", &cfg.scopes.join(" ")),
                ("state", &state),
                ("nonce", &flow.nonce),
                ("code_challenge", &pkce_challenge(&flow.verifier)),
                ("code_challenge_method", "S256"),
                ("prompt", "login"),
            ])
        );
        let mut flows = self.0.lock().expect("oidc flow lock poisoned");
        flows.retain(|_, f| f.created + FLOW_TTL_SECS > now);
        if flows.len() >= MAX_FLOWS
            && let Some(oldest) = flows
                .iter()
                .min_by_key(|(_, f)| f.created)
                .map(|(k, _)| k.clone())
        {
            flows.remove(&oldest);
        }
        flows.insert(state.clone(), flow);
        Ok((state, url))
    }

    /// Single use. `cookie_state` binds the callback to the browser that started the login.
    pub fn take(&self, state: &str, cookie_state: &str, now: u64) -> Option<Flow> {
        if state.is_empty() || !constant_time_eq(state.as_bytes(), cookie_state.as_bytes()) {
            return None;
        }
        self.0
            .lock()
            .expect("oidc flow lock poisoned")
            .remove(state)
            .filter(|f| f.created + FLOW_TTL_SECS > now)
    }
}

/// The validated identity from an id_token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcUser {
    pub sub: String,
    /// Email or preferred username, for display and device matching.
    pub upn: String,
    pub groups: Vec<String>,
    pub level: AdminLevel,
}

pub fn validate_claims(
    cfg: &OidcConfig,
    id_token: &str,
    nonce: &str,
    now: u64,
) -> Result<OidcUser, String> {
    let payload = id_token
        .split('.')
        .nth(1)
        .and_then(b64url_decode)
        .ok_or("malformed id_token")?;
    let claims: Value = serde_json::from_slice(&payload).map_err(|_| "malformed id_token")?;
    let text = |k: &str| claims.get(k).and_then(Value::as_str).unwrap_or("");
    if text("iss") != cfg.issuer {
        return Err("id_token issuer mismatch".to_string());
    }
    let audiences: Vec<&str> = match claims.get("aud") {
        Some(Value::String(a)) => vec![a.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !audiences.contains(&cfg.client_id.as_str())
        || (audiences.len() > 1 && text("azp") != cfg.client_id)
    {
        return Err("id_token audience mismatch".to_string());
    }
    let exp = claims.get("exp").and_then(Value::as_u64).unwrap_or(0);
    if exp + CLOCK_SKEW_SECS <= now {
        return Err("id_token expired".to_string());
    }
    if nonce.is_empty() || !constant_time_eq(text("nonce").as_bytes(), nonce.as_bytes()) {
        return Err("id_token nonce mismatch".to_string());
    }
    let sub = text("sub").to_string();
    if sub.is_empty() {
        return Err("id_token has no subject".to_string());
    }
    let groups: Vec<String> = match claims.get(&cfg.group_claim) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    };
    let level = groups
        .iter()
        .filter_map(|g| cfg.group_role_map.get(g).copied())
        .max()
        .ok_or("none of your groups is mapped to a panel role (see group_role_map)")?;
    let upn = [text("email"), text("preferred_username")]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or(&sub)
        .to_string();
    Ok(OidcUser {
        sub,
        upn,
        groups,
        level,
    })
}

#[derive(Debug, Clone, Deserialize)]
pub struct Discovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
}

/// HTTPS-only request to the configured identity provider.
async fn idp_request(
    cfg: &OidcConfig,
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<Value, String> {
    let url = Url::parse(url).map_err(|e| e.to_string())?;
    if !url.https {
        return Err("identity provider endpoints must be https".to_string());
    }
    let addrs = url.resolve().await.map_err(|e| format!("{e:#}"))?;
    let resp = if let Some(ref ca_cert) = cfg.ca_cert {
        let mut opts = httpc::HttpClientOptions::default();
        opts.tls.enabled = true;
        opts.tls.ca_cert = Some(ca_cert.clone());
        httpc::request_with_options(&url, &addrs, method, headers, body, &opts)
            .await
            .map_err(|e| format!("{e:#}"))?
    } else {
        httpc::request(&url, &addrs, method, headers, body)
            .await
            .map_err(|e| format!("{e:#}"))?
    };
    if resp.status != 200 {
        return Err(format!("identity provider answered HTTP {}", resp.status));
    }
    serde_json::from_slice(&resp.body).map_err(|_| "identity provider sent invalid JSON".into())
}

pub async fn discover(cfg: &OidcConfig) -> Result<Discovery, String> {
    let url = format!(
        "{}/.well-known/openid-configuration",
        cfg.issuer.trim_end_matches('/')
    );
    let doc: Discovery = serde_json::from_value(idp_request(cfg, &url, "GET", &[], b"").await?)
        .map_err(|e| format!("bad discovery document: {e}"))?;
    if doc.issuer != cfg.issuer {
        return Err("discovery issuer does not match the configured issuer".to_string());
    }
    if !doc.authorization_endpoint.starts_with("https://") {
        return Err("authorization endpoint must be https".to_string());
    }
    Ok(doc)
}

/// Exchanges the authorization code and returns the raw id_token.
pub async fn exchange_code(
    cfg: &OidcConfig,
    token_endpoint: &str,
    code: &str,
    verifier: &str,
) -> Result<String, String> {
    let mut pairs = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", cfg.redirect_uri.as_str()),
        ("client_id", cfg.client_id.as_str()),
        ("code_verifier", verifier),
    ];
    if !cfg.client_secret.is_empty() {
        pairs.push(("client_secret", cfg.client_secret.as_str()));
    }
    let headers = [(
        "Content-Type".to_string(),
        "application/x-www-form-urlencoded".to_string(),
    )];
    let reply = idp_request(
        cfg,
        token_endpoint,
        "POST",
        &headers,
        form(&pairs).as_bytes(),
    )
    .await?;
    reply
        .get("id_token")
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| "token response has no id_token".to_string())
}

// ---------------------------------------------------------------- device owners

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnerSource {
    Manual,
    Observed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceOwner {
    pub worker_id: String,
    pub user_sub: String,
    pub source: OwnerSource,
    pub last_seen: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct OwnerState {
    owners: BTreeMap<String, DeviceOwner>,
    /// SSO users seen so far: sub -> upn.
    users: BTreeMap<String, String>,
}

pub struct DeviceOwnerStore {
    path: Option<PathBuf>,
    state: Mutex<OwnerState>,
}

impl DeviceOwnerStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let state = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, OwnerState> {
        self.state.lock().expect("device owner lock poisoned")
    }

    pub fn list(&self) -> Vec<DeviceOwner> {
        self.lock().owners.values().cloned().collect()
    }

    pub fn note_user(&self, sub: &str, upn: &str) {
        let mut state = self.lock();
        if state.users.len() < 10_000 || state.users.contains_key(sub) {
            state.users.insert(sub.to_string(), upn.to_string());
            store_util::save_logged(self.path.as_deref(), &*state);
        }
    }

    /// Manual assignment; an empty `user_sub` removes the mapping.
    pub fn set_manual(&self, worker_id: &str, user_sub: &str, now: u64) {
        let mut state = self.lock();
        if user_sub.is_empty() {
            state.owners.remove(worker_id);
        } else {
            state.owners.insert(
                worker_id.to_string(),
                DeviceOwner {
                    worker_id: worker_id.to_string(),
                    user_sub: user_sub.to_string(),
                    source: OwnerSource::Manual,
                    last_seen: now,
                },
            );
        }
        store_util::save_logged(self.path.as_deref(), &*state);
    }

    /// Derives an owner from the inventory's logged-in users; never overrides a manual one.
    /// This is informational only and grants no access.
    pub fn observe(&self, worker_id: &str, logged_in: &[String], now: u64) {
        let mut state = self.lock();
        if state
            .owners
            .get(worker_id)
            .is_some_and(|o| o.source == OwnerSource::Manual)
        {
            return;
        }
        let known = |name: &str| {
            state
                .users
                .iter()
                .find(|(_, upn)| {
                    upn.eq_ignore_ascii_case(name)
                        || upn
                            .split('@')
                            .next()
                            .is_some_and(|local| local.eq_ignore_ascii_case(name))
                })
                .map(|(sub, _)| sub.clone())
        };
        let humans = || logged_in.iter().filter(|u| u.as_str() != "root");
        let Some(user_sub) = humans()
            .find_map(|u| known(u))
            .or_else(|| humans().next().map(|u| format!("local:{u}")))
        else {
            return;
        };
        state.owners.insert(
            worker_id.to_string(),
            DeviceOwner {
                worker_id: worker_id.to_string(),
                user_sub,
                source: OwnerSource::Observed,
                last_seen: now,
            },
        );
        store_util::save_logged(self.path.as_deref(), &*state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg() -> OidcConfig {
        OidcConfig {
            issuer: "https://idp.example".into(),
            client_id: "panel".into(),
            redirect_uri: "https://panel.example/auth/oidc/callback".into(),
            scopes: default_scopes(),
            group_claim: "groups".into(),
            group_role_map: HashMap::from([
                ("it".to_string(), AdminLevel::Admin),
                ("help".to_string(), AdminLevel::Operator),
            ]),
            ..Default::default()
        }
    }

    #[test]
    fn pkce_s256_matches_rfc7636() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn flow_state_is_single_use_browser_bound_and_expiring() {
        let flows = FlowStore::default();
        let (state, url) = flows
            .begin(&cfg(), "https://idp.example/auth", 100)
            .unwrap();
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("scope=openid%20profile%20email"));
        assert!(url.contains(&format!("state={state}")));
        assert!(flows.take(&state, "other", 101).is_none());
        let flow = flows.take(&state, &state, 101).unwrap();
        assert!(url.contains(&format!("nonce={}", flow.nonce)));
        assert!(url.contains(&pkce_challenge(&flow.verifier)));
        assert!(flows.take(&state, &state, 102).is_none());
        let (state, _) = flows
            .begin(&cfg(), "https://idp.example/auth", 100)
            .unwrap();
        assert!(flows.take(&state, &state, 100 + FLOW_TTL_SECS).is_none());
    }

    fn token(claims: Value) -> String {
        format!("h.{}.s", b64url(claims.to_string().as_bytes()))
    }

    #[test]
    fn claims_are_validated_and_groups_mapped() {
        let good = json!({
            "iss": "https://idp.example", "aud": "panel", "exp": 1000, "nonce": "n",
            "sub": "u1", "email": "ada@example.com", "groups": ["help", "it", "x"],
        });
        let user = validate_claims(&cfg(), &token(good.clone()), "n", 500).unwrap();
        assert_eq!(user.level, AdminLevel::Admin);
        assert_eq!(user.upn, "ada@example.com");
        for (key, value) in [
            ("iss", json!("https://evil.example")),
            ("aud", json!("other")),
            ("aud", json!(["panel", "other"])),
            ("exp", json!(10)),
            ("nonce", json!("m")),
            ("groups", json!(["x"])),
            ("sub", json!("")),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert!(
                validate_claims(&cfg(), &token(bad), "n", 500).is_err(),
                "{key}"
            );
        }
        assert!(validate_claims(&cfg(), "garbage", "n", 500).is_err());
        assert!(cfg().validate().is_ok());
        let mut insecure = cfg();
        insecure.issuer = "http://idp.example".into();
        assert!(insecure.validate().is_err());
    }

    #[test]
    fn device_owner_mapping_prefers_manual() {
        let store = DeviceOwnerStore::open(None).unwrap();
        store.note_user("sub-ada", "ada@example.com");
        store.observe("w1", &["root".into(), "ada".into()], 1);
        assert_eq!(store.list()[0].user_sub, "sub-ada");
        assert_eq!(store.list()[0].source, OwnerSource::Observed);
        store.observe("w2", &["bob".into()], 1);
        assert_eq!(store.list()[1].user_sub, "local:bob");
        store.set_manual("w1", "sub-eve", 2);
        store.observe("w1", &["ada".into()], 3);
        assert_eq!(store.list()[0].user_sub, "sub-eve");
        store.set_manual("w1", "", 4);
        assert_eq!(store.list().len(), 1);
    }
}
