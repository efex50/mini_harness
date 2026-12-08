//! Named fleet login profiles stored in ~/.mini_harness/fleet_profiles.json (U6).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::tls::TlsClientOptions;

/// One saved fleet connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetProfile {
    pub server: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub ca_cert: Option<PathBuf>,
    #[serde(default)]
    pub tls: bool,
    #[serde(default)]
    pub tls_insecure: bool,
    #[serde(default)]
    pub created_at: u64,
}

impl FleetProfile {
    pub fn new(server: impl Into<String>, token: Option<String>) -> Self {
        Self {
            server: server.into(),
            token,
            ca_cert: None,
            tls: false,
            tls_insecure: false,
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        }
    }
}

/// The on-disk profile store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetProfiles {
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, FleetProfile>,
}

/// Path used by the CLI: $HOME/.mini_harness/fleet_profiles.json.
pub fn default_profiles_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    profiles_path_for_home(&home)
}

pub fn profiles_path_for_home(home: &Path) -> PathBuf {
    home.join(".mini_harness").join("fleet_profiles.json")
}

pub fn validate_profile_name(name: &str) -> std::result::Result<(), String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err("profile name must be 1..=64 characters".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("profile name may only contain [A-Za-z0-9._-]".to_string());
    }
    Ok(())
}

/// Loads the profile store; a missing file is an empty store.
pub fn load_profiles(path: &Path) -> anyhow::Result<FleetProfiles> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(FleetProfiles::default());
        }
        Err(err) => return Err(err).with_context(|| format!("failed to read {}", path.display())),
    };
    serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in fleet profile store {}", path.display()))
}

/// Saves the store atomically with mode 0600 (parent directory 0700).
pub fn save_profiles(path: &Path, profiles: &FleetProfiles) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let json = serde_json::to_vec_pretty(profiles)?;
    let tmp = path.with_file_name(format!(
        ".fleet_profiles.json.tmp-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        #[cfg(unix)]
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod 0600 {}", tmp.display()))?;
        file.write_all(&json)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

/// Adds/replaces a profile. set_default (or the first profile) becomes the default.
pub fn upsert_profile(
    path: &Path,
    name: &str,
    profile: FleetProfile,
    set_default: bool,
) -> anyhow::Result<FleetProfiles> {
    validate_profile_name(name).map_err(anyhow::Error::msg)?;
    let mut store = load_profiles(path)?;
    store.profiles.insert(name.to_string(), profile);
    if set_default || store.default.is_none() {
        store.default = Some(name.to_string());
    }
    save_profiles(path, &store)?;
    Ok(store)
}

/// Removes a profile; returns true when it existed.
pub fn remove_profile(path: &Path, name: &str) -> anyhow::Result<bool> {
    let mut store = load_profiles(path)?;
    let existed = store.profiles.remove(name).is_some();
    if store.default.as_deref() == Some(name) {
        store.default = None;
    }
    if existed {
        save_profiles(path, &store)?;
    }
    Ok(existed)
}

impl FleetProfiles {
    /// Resolves --profile (or the default). Unknown selections are an error.
    pub fn selected<'a>(
        &'a self,
        requested: Option<&str>,
    ) -> std::result::Result<Option<(&'a str, &'a FleetProfile)>, String> {
        let name = requested.or(self.default.as_deref());
        let Some(name) = name else {
            return Ok(None);
        };
        match self.profiles.get_key_value(name) {
            Some((key, profile)) => Ok(Some((key.as_str(), profile))),
            None if requested.is_some() => Err(format!(
                "unknown fleet profile {} (known: {})",
                name,
                self.profile_names().join(", ")
            )),
            None => Ok(None),
        }
    }

    pub fn profile_names(&self) -> Vec<String> {
        self.profiles.keys().cloned().collect()
    }
}

/// Connection values after applying profile fallbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFleetConnection {
    pub server: String,
    pub token: Option<String>,
    pub tls: Option<TlsClientOptions>,
    pub profile: Option<String>,
}

/// Applies profile fallbacks for commands that did not explicitly pass --server/--token.
pub fn resolve_connection(
    path: &Path,
    server: Option<String>,
    token: Option<String>,
    tls: Option<TlsClientOptions>,
    requested_profile: Option<&str>,
) -> anyhow::Result<ResolvedFleetConnection> {
    let store = load_profiles(path)?;
    let selected = store
        .selected(requested_profile)
        .map_err(anyhow::Error::msg)?;
    let profile = selected.map(|(_, p)| p);

    let server = match server.filter(|s| !s.trim().is_empty()) {
        Some(server) => server,
        None => match profile {
            Some(p) => p.server.clone(),
            // Backwards compatible default; `fleet login` remains the way to persist a server.
            None => "127.0.0.1:7878".to_string(),
        },
    };
    let token = token.or_else(|| profile.and_then(|p| p.token.clone()));
    let tls = apply_profile_tls(tls, profile);
    Ok(ResolvedFleetConnection {
        server,
        token,
        tls,
        profile: selected.map(|(name, _)| name.to_string()),
    })
}

fn apply_profile_tls(
    tls: Option<TlsClientOptions>,
    profile: Option<&FleetProfile>,
) -> Option<TlsClientOptions> {
    let Some(profile) = profile else {
        return tls;
    };
    let mut opts = tls.unwrap_or_default();
    if opts.ca_cert.is_none() {
        opts.ca_cert = profile.ca_cert.clone();
    }
    if profile.tls {
        opts.enabled = true;
    }
    if profile.tls_insecure {
        opts.insecure_skip_verify = true;
    }
    if opts.is_enabled() { Some(opts) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(server: &str, token: Option<&str>) -> FleetProfile {
        FleetProfile::new(server, token.map(ToString::to_string))
    }

    #[test]
    fn save_load_and_default_roundtrip_with_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = profiles_path_for_home(dir.path());
        let mut p = profile("fleet.example:7878", Some("secret"));
        p.ca_cert = Some(PathBuf::from("/etc/mini/ca.pem"));
        let store = upsert_profile(&path, "prod", p.clone(), true).unwrap();
        assert_eq!(store.default.as_deref(), Some("prod"));

        let loaded = load_profiles(&path).unwrap();
        assert_eq!(loaded.default.as_deref(), Some("prod"));
        assert_eq!(loaded.profiles.get("prod"), Some(&p));

        let mode = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777
            }
            #[cfg(not(unix))]
            {
                0o600
            }
        };
        assert_eq!(mode, 0o600);

        // A second profile does not steal the default; --set-default does.
        upsert_profile(&path, "lab", profile("10.0.0.5:7878", None), false).unwrap();
        assert_eq!(
            load_profiles(&path).unwrap().default.as_deref(),
            Some("prod")
        );
        upsert_profile(&path, "lab", profile("10.0.0.5:7878", None), true).unwrap();
        assert_eq!(
            load_profiles(&path).unwrap().default.as_deref(),
            Some("lab")
        );
    }

    #[test]
    fn resolve_uses_profile_only_for_missing_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = profiles_path_for_home(dir.path());
        let mut p = profile("fleet.example:7878", Some("profile-token"));
        p.ca_cert = Some(PathBuf::from("/tmp/ca.pem"));
        p.tls = true;
        upsert_profile(&path, "prod", p, true).unwrap();

        let resolved = resolve_connection(&path, None, None, None, None).unwrap();
        assert_eq!(resolved.server, "fleet.example:7878");
        assert_eq!(resolved.token.as_deref(), Some("profile-token"));
        assert_eq!(resolved.profile.as_deref(), Some("prod"));
        let tls = resolved.tls.expect("profile TLS");
        assert!(tls.enabled);
        assert_eq!(tls.ca_cert.as_deref(), Some(Path::new("/tmp/ca.pem")));

        // Explicit values win.
        let resolved = resolve_connection(
            &path,
            Some("other:9999".to_string()),
            Some("explicit".to_string()),
            None,
            Some("prod"),
        )
        .unwrap();
        assert_eq!(resolved.server, "other:9999");
        assert_eq!(resolved.token.as_deref(), Some("explicit"));

        // Unknown named profile fails with an actionable list.
        let err = resolve_connection(&path, None, None, None, Some("nope")).unwrap_err();
        assert!(err.to_string().contains("unknown fleet profile"), "{err}");
        assert!(err.to_string().contains("prod"), "{err}");
    }

    #[test]
    fn logout_removes_profile_and_clears_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = profiles_path_for_home(dir.path());
        upsert_profile(&path, "prod", profile("a:1", None), true).unwrap();
        assert!(remove_profile(&path, "prod").unwrap());
        assert!(!remove_profile(&path, "prod").unwrap());
        let store = load_profiles(&path).unwrap();
        assert!(store.profiles.is_empty());
        assert!(store.default.is_none());
        assert_eq!(
            resolve_connection(&path, None, None, None, None)
                .unwrap()
                .server,
            "127.0.0.1:7878"
        );
    }

    #[test]
    fn profile_names_are_validated() {
        assert!(validate_profile_name("prod-eu_1").is_ok());
        assert!(validate_profile_name("bad name").is_err());
        assert!(validate_profile_name("").is_err());
        assert!(validate_profile_name(&"x".repeat(65)).is_err());
    }
}
