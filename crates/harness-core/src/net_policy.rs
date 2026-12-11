//! Per-project network and container policy.
//!
//! Network permission is deliberately independent of filesystem permission: nothing here can
//! widen what a sandbox sees on disk. Policies are only ever changed by a human surface; time
//! boxed [`NetGrant`]s live in memory and are never serialized.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

use anyhow::bail;
use serde::{Deserialize, Serialize};

/// Upper bound on the lifetime of one [`NetGrant`].
pub const NET_GRANT_MAX_TTL_SECS: u64 = 3600;

pub const PODMAN_MAX_MEMORY_MB: u32 = 2048;
pub const PODMAN_MIN_MEMORY_MB: u32 = 16;
pub const PODMAN_MAX_CPUS: f32 = 2.0;
pub const PODMAN_MIN_CPUS: f32 = 0.1;
pub const PODMAN_MAX_PIDS: u32 = 512;
pub const PODMAN_MIN_PIDS: u32 = 16;
pub const PODMAN_MAX_TIMEOUT_SECS: u32 = 1800;
const PODMAN_MAX_REGISTRIES: usize = 16;

/// Whether sandboxed commands may reach the network. Ordered from most to least restrictive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetPolicy {
    #[default]
    Off,
    Ask,
    On,
}

impl NetPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Ask => "ask",
            Self::On => "on",
        }
    }
}

impl fmt::Display for NetPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NetPolicy {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "ask" => Ok(Self::Ask),
            "on" => Ok(Self::On),
            _ => bail!("unknown net policy (expected off|ask|on)"),
        }
    }
}

/// Whether the rootless Podman executor may be used. Grants no network by itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PodmanPolicy {
    #[default]
    Off,
    Ask,
    On,
}

impl PodmanPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Ask => "ask",
            Self::On => "on",
        }
    }
}

impl fmt::Display for PodmanPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PodmanPolicy {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "ask" => Ok(Self::Ask),
            "on" => Ok(Self::On),
            _ => bail!("unknown podman policy (expected off|ask|on)"),
        }
    }
}

/// Whether `git`/`gh` may run on the host (with the user's credentials) from the shell tool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitPolicy {
    #[default]
    Off,
    On,
}

impl GitPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
        }
    }
}

impl fmt::Display for GitPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GitPolicy {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "on" => Ok(Self::On),
            _ => bail!("unknown git policy (expected off|on)"),
        }
    }
}

/// Resource ceilings applied to every container run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PodmanLimits {
    pub max_memory_mb: u32,
    pub max_cpus: f32,
    pub max_pids: u32,
    pub max_timeout_secs: u32,
    pub allowed_registries: Vec<String>,
}

impl Default for PodmanLimits {
    fn default() -> Self {
        Self {
            max_memory_mb: PODMAN_MAX_MEMORY_MB,
            max_cpus: PODMAN_MAX_CPUS,
            max_pids: PODMAN_MAX_PIDS,
            max_timeout_secs: PODMAN_MAX_TIMEOUT_SECS,
            allowed_registries: ["docker.io", "ghcr.io", "quay.io"]
                .map(String::from)
                .to_vec(),
        }
    }
}

/// `host[.host]*[:port]` in lowercase; anything else never enters the allowlist.
fn is_registry_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    let name_ok = !name.is_empty()
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'));
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    name_ok && port_ok
}

impl PodmanLimits {
    /// Copy with every value forced into the server-side bounds.
    pub fn clamped(&self) -> Self {
        let max_cpus = if self.max_cpus.is_finite() {
            self.max_cpus.clamp(PODMAN_MIN_CPUS, PODMAN_MAX_CPUS)
        } else {
            PODMAN_MAX_CPUS
        };
        Self {
            max_memory_mb: self
                .max_memory_mb
                .clamp(PODMAN_MIN_MEMORY_MB, PODMAN_MAX_MEMORY_MB),
            max_cpus,
            max_pids: self.max_pids.clamp(PODMAN_MIN_PIDS, PODMAN_MAX_PIDS),
            max_timeout_secs: if self.max_timeout_secs == 0 {
                0
            } else {
                self.max_timeout_secs.clamp(1, PODMAN_MAX_TIMEOUT_SECS)
            },
            allowed_registries: self
                .allowed_registries
                .iter()
                .filter(|r| is_registry_host(r))
                .take(PODMAN_MAX_REGISTRIES)
                .cloned()
                .collect(),
        }
    }

    /// The stricter of two limit sets (used so a child agent can never exceed its parent).
    pub fn intersect(&self, other: &Self) -> Self {
        let max_timeout_secs = match (self.max_timeout_secs, other.max_timeout_secs) {
            (0, 0) => 0,
            (0, b) => b,
            (a, 0) => a,
            (a, b) => a.min(b),
        };
        Self {
            max_memory_mb: self.max_memory_mb.min(other.max_memory_mb),
            max_cpus: self.max_cpus.min(other.max_cpus),
            max_pids: self.max_pids.min(other.max_pids),
            max_timeout_secs,
            allowed_registries: self
                .allowed_registries
                .iter()
                .filter(|r| other.allowed_registries.contains(r))
                .cloned()
                .collect(),
        }
    }
}

/// Resolves a container timeout from `requested` and the project `max_timeout_secs` ceiling
/// (`0` = unlimited on either side).
pub fn resolve_podman_timeout_secs(requested: u32, max_timeout_secs: u32) -> Option<u32> {
    match (requested, max_timeout_secs) {
        (0, 0) => None,
        (0, cap) => Some(cap),
        (req, 0) => Some(req),
        (req, cap) => Some(req.min(cap)),
    }
}

/// Human-approved, time-boxed network permission. Intentionally not `Serialize`: it must not
/// survive a restart or travel over the wire.
#[derive(Debug, Clone)]
pub struct NetGrant {
    pub project_id: String,
    /// Only this session may use the grant; child subagents do not inherit it.
    pub session_id: String,
    /// Monotonic deadline.
    pub expires_at: Instant,
    pub approved_by: String,
    pub request_id: [u8; 16],
}

impl NetGrant {
    /// Rejects empty identifiers and deadlines that are past or beyond the TTL ceiling.
    pub fn validate(&self, now: Instant) -> anyhow::Result<()> {
        if self.project_id.is_empty() || self.session_id.is_empty() || self.approved_by.is_empty() {
            bail!("net grant needs a project_id, a session_id and an approver");
        }
        if self.expires_at <= now {
            bail!("net grant is already expired");
        }
        if self.expires_at.duration_since(now) > Duration::from_secs(NET_GRANT_MAX_TTL_SECS) {
            bail!("net grant exceeds the maximum ttl of {NET_GRANT_MAX_TTL_SECS}s");
        }
        Ok(())
    }
}

/// Upper bound on the lifetime of one [`BrowserGrant`].
pub const BROWSER_GRANT_MAX_TTL_SECS: u64 = 900;
/// Upper bound on the actions of one [`BrowserGrant`].
pub const BROWSER_GRANT_MAX_ACTIONS: u32 = 200;

/// Approved, time and action boxed permission to drive the isolated browser. Intentionally not
/// `Serialize`: it lives in memory only.
#[derive(Debug, Clone)]
pub struct BrowserGrant {
    /// Only this session may use the grant; child subagents do not inherit it.
    pub holder_session: String,
    pub approved_by: String,
    /// Monotonic deadline.
    pub expires_at: Instant,
    pub max_actions: u32,
    pub actions_used: u32,
}

impl BrowserGrant {
    /// Rejects empty identifiers, deadlines that are past or beyond the TTL ceiling and action
    /// budgets that are empty, spent or beyond the ceiling.
    pub fn validate(&self, now: Instant) -> anyhow::Result<()> {
        if self.holder_session.is_empty() || self.approved_by.is_empty() {
            bail!("browser grant needs a holder session and an approver");
        }
        if self.expires_at <= now {
            bail!("browser grant is already expired");
        }
        if self.expires_at.duration_since(now) > Duration::from_secs(BROWSER_GRANT_MAX_TTL_SECS) {
            bail!("browser grant exceeds the maximum ttl of {BROWSER_GRANT_MAX_TTL_SECS}s");
        }
        if self.max_actions > BROWSER_GRANT_MAX_ACTIONS || self.actions_used >= self.max_actions {
            bail!("browser grant needs 1..={BROWSER_GRANT_MAX_ACTIONS} unused actions");
        }
        Ok(())
    }

    /// Whether `session_id` may perform one more action at `now`.
    pub fn permits(&self, session_id: &str, now: Instant) -> bool {
        !session_id.is_empty()
            && self.holder_session == session_id
            && now < self.expires_at
            && self.actions_used < self.max_actions
    }
}

/// The single decision the sandbox acts on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NetMode {
    /// No network.
    #[default]
    None,
    /// A private network namespace with a user-mode stack. Never the host namespace.
    UserNet,
}

pub fn effective_net(p: NetPolicy, g: Option<&NetGrant>, now: Instant, sid: &str) -> NetMode {
    match p {
        NetPolicy::Off => NetMode::None,
        NetPolicy::On => NetMode::UserNet,
        NetPolicy::Ask => match g {
            Some(g) if !sid.is_empty() && g.session_id == sid && now < g.expires_at => {
                NetMode::UserNet
            }
            _ => NetMode::None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(session: &str, expires_at: Instant) -> NetGrant {
        NetGrant {
            project_id: "p".into(),
            session_id: session.into(),
            expires_at,
            approved_by: "admin".into(),
            request_id: [7; 16],
        }
    }

    #[test]
    fn missing_fields_in_old_project_json_default_to_off() {
        #[derive(Deserialize)]
        struct Escape {
            #[serde(default)]
            net_policy: NetPolicy,
            #[serde(default)]
            podman_policy: PodmanPolicy,
            #[serde(default)]
            podman_limits: PodmanLimits,
        }
        let escape: Escape = serde_json::from_str("{}").expect("old json");
        assert_eq!(escape.net_policy, NetPolicy::Off);
        assert_eq!(escape.podman_policy, PodmanPolicy::Off);
        assert_eq!(escape.podman_limits, PodmanLimits::default());
        let partial: PodmanLimits =
            serde_json::from_str(r#"{"max_pids":64}"#).expect("partial limits");
        assert_eq!(partial.max_pids, 64);
        assert_eq!(partial.max_memory_mb, 2048);
    }

    #[test]
    fn policies_round_trip_through_strings_and_serde() {
        for p in [NetPolicy::Off, NetPolicy::Ask, NetPolicy::On] {
            assert_eq!(p.to_string().parse::<NetPolicy>().ok(), Some(p));
            assert_eq!(serde_json::to_string(&p).ok(), Some(format!("\"{p}\"")));
        }
        for p in [PodmanPolicy::Off, PodmanPolicy::Ask, PodmanPolicy::On] {
            assert_eq!(p.to_string().parse::<PodmanPolicy>().ok(), Some(p));
        }
        assert!("yes".parse::<NetPolicy>().is_err());
        assert!("".parse::<PodmanPolicy>().is_err());
    }

    #[test]
    fn effective_net_requires_matching_unexpired_grant_when_asking() {
        let now = Instant::now();
        let g = grant("s1", now + Duration::from_secs(10));
        let mode = |p, g: Option<&NetGrant>, at, sid| effective_net(p, g, at, sid);
        assert_eq!(mode(NetPolicy::Off, Some(&g), now, "s1"), NetMode::None);
        assert_eq!(mode(NetPolicy::On, None, now, ""), NetMode::UserNet);
        assert_eq!(mode(NetPolicy::Ask, None, now, "s1"), NetMode::None);
        assert_eq!(mode(NetPolicy::Ask, Some(&g), now, "s1"), NetMode::UserNet);
        assert_eq!(mode(NetPolicy::Ask, Some(&g), now, "child"), NetMode::None);
        assert_eq!(
            mode(NetPolicy::Ask, Some(&g), g.expires_at, "s1"),
            NetMode::None
        );
    }

    #[test]
    fn grant_validation_and_limit_clamping() {
        let now = Instant::now();
        assert!(
            grant("s", now + Duration::from_secs(60))
                .validate(now)
                .is_ok()
        );
        assert!(grant("s", now).validate(now).is_err());
        assert!(
            grant("", now + Duration::from_secs(60))
                .validate(now)
                .is_err()
        );
        assert!(
            grant("s", now + Duration::from_secs(3601))
                .validate(now)
                .is_err()
        );

        let wild = PodmanLimits {
            max_memory_mb: u32::MAX,
            max_cpus: f32::NAN,
            max_pids: 0,
            max_timeout_secs: 0,
            allowed_registries: vec!["ghcr.io".into(), "-x".into(), "a b".into()],
        }
        .clamped();
        assert_eq!(wild.max_memory_mb, 2048);
        assert_eq!(wild.max_cpus, 2.0);
        assert_eq!(wild.max_pids, PODMAN_MIN_PIDS);
        assert_eq!(wild.max_timeout_secs, 0);
        assert_eq!(wild.allowed_registries, vec!["ghcr.io".to_string()]);

        let capped = PodmanLimits {
            max_timeout_secs: u32::MAX,
            ..PodmanLimits::default()
        }
        .clamped();
        assert_eq!(capped.max_timeout_secs, PODMAN_MAX_TIMEOUT_SECS);
    }

    #[test]
    fn podman_limits_intersect_treats_zero_as_unlimited() {
        let with_timeout = |max_timeout_secs: u32| PodmanLimits {
            max_timeout_secs,
            ..PodmanLimits::default()
        };
        assert_eq!(
            with_timeout(0).intersect(&with_timeout(0)).max_timeout_secs,
            0
        );
        assert_eq!(
            with_timeout(0)
                .intersect(&with_timeout(600))
                .max_timeout_secs,
            600
        );
        assert_eq!(
            with_timeout(600)
                .intersect(&with_timeout(0))
                .max_timeout_secs,
            600
        );
        assert_eq!(
            with_timeout(900)
                .intersect(&with_timeout(600))
                .max_timeout_secs,
            600
        );
        assert_eq!(
            with_timeout(120)
                .intersect(&with_timeout(600))
                .max_timeout_secs,
            120
        );
    }

    #[test]
    fn resolve_podman_timeout_handles_zero_and_caps() {
        assert_eq!(resolve_podman_timeout_secs(0, 0), None);
        assert_eq!(resolve_podman_timeout_secs(0, 600), Some(600));
        assert_eq!(resolve_podman_timeout_secs(120, 0), Some(120));
        assert_eq!(resolve_podman_timeout_secs(120, 600), Some(120));
        assert_eq!(resolve_podman_timeout_secs(900, 600), Some(600));
    }
}
