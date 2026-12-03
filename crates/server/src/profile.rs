//! U1 security profiles: one choice (`--profile dev|lan|internet`) selecting coherent defaults.

use std::net::SocketAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecurityProfile {
    Dev,
    Lan,
    Internet,
}

/// Defaults implied by a profile (or by running without one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileDefaults {
    pub require_worker_approval: bool,
    pub disable_legacy_worker_token: bool,
    /// Step-up re-auth window in seconds; `0` disables step-up.
    pub step_up_ttl_secs: u64,
    pub tls_required: bool,
    pub loopback_only: bool,
    /// Admin login/bearer failures tolerated per `auth_window`.
    pub auth_max_failures: u32,
    pub auth_window: Duration,
    /// Worker enrollment attempts per IP per minute.
    pub enroll_per_min: u32,
}

impl ProfileDefaults {
    /// Behaviour of a server started without `--profile`.
    pub const UNPROFILED: Self = Self {
        require_worker_approval: false,
        disable_legacy_worker_token: false,
        step_up_ttl_secs: 300,
        tls_required: false,
        loopback_only: false,
        auth_max_failures: 5,
        auth_window: Duration::from_secs(60),
        enroll_per_min: 30,
    };

    pub fn of(profile: Option<SecurityProfile>) -> Self {
        profile.map_or(Self::UNPROFILED, SecurityProfile::defaults)
    }

    pub fn step_up_enabled(&self) -> bool {
        self.step_up_ttl_secs > 0
    }
}

impl SecurityProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Lan => "lan",
            Self::Internet => "internet",
        }
    }

    pub fn defaults(self) -> ProfileDefaults {
        let base = ProfileDefaults::UNPROFILED;
        match self {
            Self::Dev => ProfileDefaults {
                step_up_ttl_secs: 0,
                loopback_only: true,
                ..base
            },
            Self::Lan => ProfileDefaults {
                disable_legacy_worker_token: true,
                step_up_ttl_secs: 900,
                ..base
            },
            Self::Internet => ProfileDefaults {
                require_worker_approval: true,
                disable_legacy_worker_token: true,
                step_up_ttl_secs: 300,
                tls_required: true,
                auth_window: Duration::from_secs(15 * 60),
                enroll_per_min: 10,
                ..base
            },
        }
    }

    /// Relative strictness, used to detect profile downgrades (no profile sits between dev and lan).
    pub fn rank(profile: Option<Self>) -> u8 {
        match profile {
            Some(Self::Dev) => 0,
            None => 1,
            Some(Self::Lan) => 2,
            Some(Self::Internet) => 3,
        }
    }
}

/// Whether a `host:port` listen string can only be reached from this machine.
pub fn is_loopback_listen(listen: &str) -> bool {
    if let Ok(addr) = listen.parse::<SocketAddr>() {
        return addr.ip().is_loopback();
    }
    listen
        .rsplit_once(':')
        .map_or(listen, |(host, _)| host)
        .eq_ignore_ascii_case("localhost")
}

/// Checks the listeners against the profile's bind/TLS rules; errors name the fix.
pub fn check_bind(
    profile: Option<SecurityProfile>,
    listeners: &[(&str, &str)],
    tls: bool,
    admin_insecure: bool,
) -> anyhow::Result<()> {
    let Some(profile) = profile else {
        return Ok(());
    };
    let defaults = profile.defaults();
    for (label, listen) in listeners {
        if is_loopback_listen(listen) {
            continue;
        }
        if defaults.loopback_only {
            anyhow::bail!(
                "profile {} only allows loopback binds, but {label} is `{listen}`; bind 127.0.0.1 or use --profile lan",
                profile.as_str()
            );
        }
        if defaults.tls_required && !tls {
            anyhow::bail!(
                "profile {} requires TLS for non-loopback {label} `{listen}`; pass --tls-cert/--tls-key (see `serve init --tls`) or bind loopback",
                profile.as_str()
            );
        }
    }
    if profile == SecurityProfile::Internet && admin_insecure {
        anyhow::bail!("profile internet does not allow --admin-insecure; remove it and enable TLS");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_defaults_match_the_spec() {
        let dev = SecurityProfile::Dev.defaults();
        assert!(dev.loopback_only && !dev.disable_legacy_worker_token);
        assert!(!dev.require_worker_approval && !dev.step_up_enabled() && !dev.tls_required);
        let lan = SecurityProfile::Lan.defaults();
        assert!(lan.disable_legacy_worker_token && !lan.require_worker_approval);
        assert!(lan.step_up_ttl_secs > ProfileDefaults::UNPROFILED.step_up_ttl_secs);
        assert!(!lan.tls_required);
        let net = SecurityProfile::Internet.defaults();
        assert!(net.tls_required && net.disable_legacy_worker_token);
        assert!(net.require_worker_approval && net.step_up_enabled());
        assert!(net.enroll_per_min < lan.enroll_per_min && net.auth_window > lan.auth_window);
    }

    #[test]
    fn bind_rules_fail_closed_with_a_fix() {
        let dev = Some(SecurityProfile::Dev);
        let net = Some(SecurityProfile::Internet);
        assert!(check_bind(dev, &[("--listen", "127.0.0.1:1")], false, false).is_ok());
        assert!(check_bind(dev, &[("--listen", "localhost:1")], false, false).is_ok());
        let err = check_bind(dev, &[("--listen", "0.0.0.0:1")], true, false).unwrap_err();
        assert!(err.to_string().contains("--profile lan"), "{err}");
        let err = check_bind(net, &[("--admin-listen", "10.0.0.1:1")], false, false).unwrap_err();
        assert!(err.to_string().contains("--tls-cert"), "{err}");
        assert!(check_bind(net, &[("--listen", "0.0.0.0:1")], true, false).is_ok());
        assert!(check_bind(net, &[("--listen", "127.0.0.1:1")], false, true).is_err());
        assert!(check_bind(None, &[("--listen", "0.0.0.0:1")], false, true).is_ok());
    }
}
