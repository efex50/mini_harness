//! F20: webhook notifications signed with HMAC-SHA256, an SSRF guard, retry with exponential
//! backoff and a bounded dead-letter ring.

use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fleet::httpc::{self, Url, is_public_ip};
use crate::fleet::proto::random_hex_secure;
use crate::fleet::store_util;

pub const EVENTS: [&str; 5] = [
    "worker.offline",
    "task.failed",
    "token.expiring",
    "disk.high",
    "task.interrupted",
];
pub const MAX_ATTEMPTS: u32 = 5;
const MAX_WEBHOOKS: usize = 32;
const DEAD_LETTER_CAP: usize = 100;
const MAX_INFLIGHT: usize = 128;
const BASE_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookFormat {
    #[default]
    Generic,
    Slack,
    Discord,
    Ntfy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Webhook {
    pub id: String,
    pub url: String,
    pub format: WebhookFormat,
    /// Empty = all events.
    pub events: Vec<String>,
    pub secret: String,
}

#[derive(Debug, Deserialize)]
pub struct WebhookInput {
    pub url: String,
    #[serde(default)]
    pub format: WebhookFormat,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub secret: Option<String>,
}

impl Webhook {
    /// Listing view: no secret, and the URL path (often itself a secret) is masked.
    pub fn public_view(&self) -> Value {
        let url = Url::parse(&self.url)
            .map(|u| {
                format!(
                    "{}://{}:{}/…",
                    if u.https { "https" } else { "http" },
                    u.host,
                    u.port
                )
            })
            .unwrap_or_default();
        json!({ "id": self.id, "url": url, "format": self.format, "events": self.events })
    }
}

#[derive(Debug, Clone, Default)]
pub struct SsrfPolicy {
    /// Hosts (lowercase) that may resolve to non-public addresses.
    pub allow_hosts: Vec<String>,
    /// Permit plain HTTP to loopback; for tests only.
    pub allow_insecure_localhost: bool,
}

impl SsrfPolicy {
    /// `MINI_HARNESS_WEBHOOK_ALLOW=host1,host2` allowlists internal receivers.
    pub fn from_env() -> Self {
        Self {
            allow_hosts: std::env::var("MINI_HARNESS_WEBHOOK_ALLOW")
                .unwrap_or_default()
                .split(',')
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .collect(),
            allow_insecure_localhost: false,
        }
    }

    /// Scheme check, then validates every resolved address.
    pub fn check(&self, url: &Url, addrs: &[SocketAddr]) -> Result<(), String> {
        let local_test =
            self.allow_insecure_localhost && addrs.iter().all(|a| a.ip().is_loopback());
        if local_test {
            return Ok(());
        }
        if !url.https {
            return Err("webhook URL must use https".to_string());
        }
        if self.allow_hosts.contains(&url.host) {
            return Ok(());
        }
        match addrs.iter().find(|a| !is_public_ip(a.ip())) {
            Some(bad) => Err(format!(
                "webhook host resolves to non-public address {} (allow it with \
                 MINI_HARNESS_WEBHOOK_ALLOW={})",
                bad.ip(),
                url.host
            )),
            None => Ok(()),
        }
    }

    /// Resolves and checks `raw`; the returned addresses are the only ones to connect to.
    pub async fn resolve_checked(&self, raw: &str) -> Result<(Url, Vec<SocketAddr>), String> {
        let url = Url::parse(raw).map_err(|e| e.to_string())?;
        let addrs = url.resolve().await.map_err(|e| e.to_string())?;
        self.check(&url, &addrs)?;
        Ok((url, addrs))
    }
}

/// `sha256=<hex HMAC(secret, "<ts>.<body>")>`.
pub fn sign(secret: &str, timestamp: u64, body: &[u8]) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let mut msg = format!("{timestamp}.").into_bytes();
    msg.extend_from_slice(body);
    let tag = ring::hmac::sign(&key, &msg);
    let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={hex}")
}

/// Body and extra headers for one event in the target's format.
pub fn render(
    format: WebhookFormat,
    event: &str,
    ts: u64,
    data: &Value,
) -> (Vec<u8>, Vec<(String, String)>) {
    let text = format!("[mini_harness] {event}: {data}");
    let text: String = text.chars().take(1800).collect();
    let json_header = ("Content-Type".to_string(), "application/json".to_string());
    match format {
        WebhookFormat::Generic => (
            json!({ "event": event, "ts": ts, "data": data })
                .to_string()
                .into_bytes(),
            vec![json_header],
        ),
        WebhookFormat::Slack => (
            json!({ "text": text }).to_string().into_bytes(),
            vec![json_header],
        ),
        WebhookFormat::Discord => (
            // No mentions: event data can contain attacker-chosen text.
            json!({ "content": text, "allowed_mentions": { "parse": [] } })
                .to_string()
                .into_bytes(),
            vec![json_header],
        ),
        WebhookFormat::Ntfy => (
            text.into_bytes(),
            vec![
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("Title".to_string(), format!("mini_harness {event}")),
            ],
        ),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeadLetter {
    pub webhook_id: String,
    pub event: String,
    pub ts: u64,
    pub attempts: u32,
    pub error: String,
}

/// Runs `attempt` up to [`MAX_ATTEMPTS`] times, doubling `base` between tries.
pub async fn retry<F, Fut>(base: Duration, mut attempt: F) -> Result<u32, String>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut delay = base;
    let mut last = String::new();
    for n in 1..=MAX_ATTEMPTS {
        match attempt(n).await {
            Ok(()) => return Ok(n),
            Err(err) => last = err,
        }
        if n < MAX_ATTEMPTS {
            tokio::time::sleep(delay).await;
            delay = delay.saturating_mul(2);
        }
    }
    Err(last)
}

pub struct WebhookStore {
    path: Option<PathBuf>,
    hooks: Mutex<Vec<Webhook>>,
    dead: Mutex<VecDeque<DeadLetter>>,
    inflight: AtomicUsize,
    pub policy: SsrfPolicy,
}

impl WebhookStore {
    pub fn open(path: Option<PathBuf>, policy: SsrfPolicy) -> anyhow::Result<Self> {
        let hooks = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            hooks: Mutex::new(hooks),
            dead: Mutex::new(VecDeque::new()),
            inflight: AtomicUsize::new(0),
            policy,
        })
    }

    pub fn list(&self) -> Vec<Webhook> {
        self.hooks.lock().expect("webhook lock poisoned").clone()
    }

    pub fn dead_letters(&self) -> Vec<DeadLetter> {
        self.dead
            .lock()
            .expect("dead letter lock poisoned")
            .iter()
            .cloned()
            .collect()
    }

    fn push_dead(&self, letter: DeadLetter) {
        let mut dead = self.dead.lock().expect("dead letter lock poisoned");
        dead.push_back(letter);
        while dead.len() > DEAD_LETTER_CAP {
            dead.pop_front();
        }
    }

    /// Validates (including the SSRF guard) and stores a webhook.
    pub async fn add(&self, input: WebhookInput) -> Result<Webhook, String> {
        self.policy.resolve_checked(&input.url).await?;
        if let Some(bad) = input.events.iter().find(|e| !EVENTS.contains(&e.as_str())) {
            return Err(format!(
                "unknown event `{bad}` (known: {})",
                EVENTS.join(", ")
            ));
        }
        let secret = match input.secret {
            Some(s) if s.len() >= 16 && s.len() <= 256 => s,
            Some(_) => return Err("secret must be 16..=256 characters".to_string()),
            None => random_hex_secure(32).map_err(|e| e.to_string())?,
        };
        let hook = Webhook {
            id: format!("wh_{}", random_hex_secure(8).map_err(|e| e.to_string())?),
            url: input.url,
            format: input.format,
            events: input.events,
            secret,
        };
        let mut hooks = self.hooks.lock().expect("webhook lock poisoned");
        if hooks.len() >= MAX_WEBHOOKS {
            return Err(format!("at most {MAX_WEBHOOKS} webhooks"));
        }
        hooks.push(hook.clone());
        store_util::save_logged(self.path.as_deref(), &*hooks);
        Ok(hook)
    }

    pub fn remove(&self, id: &str) -> bool {
        let mut hooks = self.hooks.lock().expect("webhook lock poisoned");
        let before = hooks.len();
        hooks.retain(|h| h.id != id);
        let removed = hooks.len() != before;
        if removed {
            store_util::save_logged(self.path.as_deref(), &*hooks);
        }
        removed
    }

    async fn send_once(&self, hook: &Webhook, event: &str, data: &Value) -> Result<(), String> {
        let ts = store_util::now_unix();
        let (body, mut headers) = render(hook.format, event, ts, data);
        headers.push(("X-MH-Timestamp".to_string(), ts.to_string()));
        headers.push(("X-MH-Signature".to_string(), sign(&hook.secret, ts, &body)));
        // Re-resolved and re-checked on every attempt (DNS may change).
        let (url, addrs) = self.policy.resolve_checked(&hook.url).await?;
        let resp = httpc::request(&url, &addrs, "POST", &headers, &body)
            .await
            .map_err(|e| format!("{e:#}"))?;
        if (200..300).contains(&resp.status) {
            Ok(())
        } else {
            Err(format!("HTTP {}", resp.status))
        }
    }

    /// Delivers to one target with retries; failures land in the dead-letter ring.
    pub async fn deliver(&self, hook: &Webhook, event: &str, data: &Value, base: Duration) {
        if let Err(error) = retry(base, |_| self.send_once(hook, event, data)).await {
            self.push_dead(DeadLetter {
                webhook_id: hook.id.clone(),
                event: event.to_string(),
                ts: store_util::now_unix(),
                attempts: MAX_ATTEMPTS,
                error,
            });
        }
    }

    /// Fire-and-forget fan-out of `event` to subscribed webhooks.
    pub fn emit(self: &Arc<Self>, event: &str, data: Value) {
        for hook in self.list() {
            if !hook.events.is_empty() && !hook.events.iter().any(|e| e == event) {
                continue;
            }
            if self.inflight.fetch_add(1, Ordering::SeqCst) >= MAX_INFLIGHT {
                self.inflight.fetch_sub(1, Ordering::SeqCst);
                self.push_dead(DeadLetter {
                    webhook_id: hook.id,
                    event: event.to_string(),
                    ts: store_util::now_unix(),
                    attempts: 0,
                    error: "delivery queue full".to_string(),
                });
                continue;
            }
            let store = Arc::clone(self);
            let event = event.to_string();
            let data = data.clone();
            tokio::spawn(async move {
                store.deliver(&hook, &event, &data, BASE_DELAY).await;
                store.inflight.fetch_sub(1, Ordering::SeqCst);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn hmac_matches_rfc4231_construction() {
        // RFC 4231 case 2 split as "<ts>.<body>".
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"Jefe");
        let tag = ring::hmac::sign(&key, b"what do ya want for nothing?");
        let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let signed = sign("secret", 5, b"{}");
        assert!(signed.starts_with("sha256=") && signed.len() == 71);
        assert_ne!(signed, sign("secret", 6, b"{}"));
        assert_ne!(signed, sign("other", 5, b"{}"));
    }

    #[test]
    fn ssrf_guard() {
        let policy = SsrfPolicy::default();
        let addr = |s: &str| vec![s.parse::<SocketAddr>().unwrap()];
        let https = Url::parse("https://hooks.example/x").unwrap();
        assert!(policy.check(&https, &addr("93.184.216.34:443")).is_ok());
        for bad in [
            "127.0.0.1:443",
            "10.0.0.5:443",
            "169.254.169.254:443",
            "[::1]:443",
        ] {
            assert!(policy.check(&https, &addr(bad)).is_err(), "{bad}");
        }
        let http = Url::parse("http://hooks.example/x").unwrap();
        assert!(policy.check(&http, &addr("93.184.216.34:80")).is_err());
        let allowed = SsrfPolicy {
            allow_hosts: vec!["hooks.example".into()],
            ..Default::default()
        };
        assert!(allowed.check(&https, &addr("10.0.0.5:443")).is_ok());
        let test = SsrfPolicy {
            allow_insecure_localhost: true,
            ..Default::default()
        };
        assert!(test.check(&http, &addr("127.0.0.1:80")).is_ok());
        assert!(test.check(&http, &addr("10.0.0.1:80")).is_err());
    }

    #[tokio::test]
    async fn retries_then_dead_letters_and_ring_is_bounded() {
        let mut calls = 0;
        let ok = retry(Duration::from_millis(1), |n| {
            calls += 1;
            async move { if n < 3 { Err("no".into()) } else { Ok(()) } }
        })
        .await;
        assert_eq!((ok, calls), (Ok(3), 3));

        // Receiver that always answers 500.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = s
                    .write_all(b"HTTP/1.1 500 x\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        });
        let store = WebhookStore::open(
            None,
            SsrfPolicy {
                allow_insecure_localhost: true,
                ..Default::default()
            },
        )
        .unwrap();
        let hook = store
            .add(WebhookInput {
                url: format!("http://{addr}/hook"),
                format: WebhookFormat::Generic,
                events: vec![],
                secret: None,
            })
            .await
            .unwrap();
        store
            .deliver(&hook, "disk.high", &json!({}), Duration::from_millis(1))
            .await;
        let dead = store.dead_letters();
        assert_eq!(dead.len(), 1);
        assert_eq!(dead[0].error, "HTTP 500");
        let first = rx.recv().await.unwrap();
        assert!(first.contains("X-MH-Signature: sha256="));
        assert!(first.contains("X-MH-Timestamp: "));
        for _ in 0..DEAD_LETTER_CAP + 5 {
            store.push_dead(dead[0].clone());
        }
        assert_eq!(store.dead_letters().len(), DEAD_LETTER_CAP);
        assert!(!hook.public_view().to_string().contains(&hook.secret));
        assert!(store.remove(&hook.id));
    }

    #[tokio::test]
    async fn rejects_private_targets_and_unknown_events() {
        let store = WebhookStore::open(None, SsrfPolicy::default()).unwrap();
        let input = |url: &str, events: Vec<String>| WebhookInput {
            url: url.into(),
            format: WebhookFormat::Slack,
            events,
            secret: None,
        };
        assert!(
            store
                .add(input("https://127.0.0.1/x", vec![]))
                .await
                .is_err()
        );
        assert!(store.add(input("http://1.1.1.1/x", vec![])).await.is_err());
        assert!(
            store
                .add(input("https://1.1.1.1/x", vec!["nope".into()]))
                .await
                .is_err()
        );
    }
}
