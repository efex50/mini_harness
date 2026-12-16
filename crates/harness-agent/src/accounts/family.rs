//! Account family contract, static registry, and strict SQLite/CLI codec.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use harness_core::error::FetchOutcome;
use serde::{Deserialize, Serialize};

use super::{Account, AccountStore, CheckReport, QuotaBucket, families};
use crate::config::BackendPreset;

/// Heap-allocated `Send` future returned by object-safe [`AccountFamily`] methods.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// How a provider CLI locates its account-specific configuration directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigMountKind {
    /// CLI reads its config dir from `env_var` (`CLAUDE_CONFIG_DIR` or `CODEX_HOME`).
    EnvDir {
        env_var: &'static str,
        home_subdir: Option<&'static str>,
        host_dotdir: &'static str,
    },
    /// CLI has no config-dir env var; binds `<home>` over `$HOME/<host_dotdir>`.
    BindOverHostDotdir { host_dotdir: &'static str },
}

impl ConfigMountKind {
    /// Name of the host dotdir under `$HOME` masked or bound for this family.
    pub const fn host_dotdir(self) -> &'static str {
        match self {
            Self::EnvDir { host_dotdir, .. } | Self::BindOverHostDotdir { host_dotdir } => {
                host_dotdir
            }
        }
    }

    /// Optional subdirectory inside an account's home directory that holds CLI config.
    pub const fn home_subdir(self) -> Option<&'static str> {
        match self {
            Self::EnvDir { home_subdir, .. } => home_subdir,
            Self::BindOverHostDotdir { .. } => None,
        }
    }

    /// Environment variable carrying the config dir, when the CLI supports one.
    pub const fn env_var(self) -> Option<&'static str> {
        match self {
            Self::EnvDir { env_var, .. } => Some(env_var),
            Self::BindOverHostDotdir { .. } => None,
        }
    }

    /// Effective configuration directory for an account given its private `account_home`.
    pub fn config_dir(self, account_home: &Path) -> PathBuf {
        match self.home_subdir() {
            Some(sub) => account_home.join(sub),
            None => account_home.to_path_buf(),
        }
    }
}

/// Interactive login lifecycle for a provider CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMode {
    /// Interactive command exits when sign-in completes (`claude auth login`).
    InteractiveExit,
    /// Interactive command stays in a REPL; poll `check()` and kill on success (`agy`).
    InteractiveReplPoll,
    /// Requires a local interactive TTY device login (`codex login --device-auth`);
    /// forbidden remotely (e.g. Telegram `/accounts add`).
    LocalDeviceOnly,
}

/// Declarative metadata for one independent per-model-group quota bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaGroupSpec {
    pub id: &'static str,
    pub display_title: &'static str,
    pub sample_model: &'static str,
    /// Relative capacity multiplier vs a standard full-sized quota group (`1.0`).
    /// Small absolute-capacity buckets (e.g. `agy/claude/gpt`) declare a value `< 1.0`.
    pub capacity_factor: f64,
}

/// Pure static descriptor for one account family.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AccountFamilySpec {
    pub id: &'static str,
    pub cli_program: &'static str,
    pub login_args: &'static [&'static str],
    pub status_args: &'static [&'static str],
    pub login_mode: LoginMode,
    /// Exact HTTPS host allowlist for remote Telegram OAuth URLs; MUST be empty for LocalDeviceOnly.
    pub remote_login_hosts: &'static [&'static str],
    pub isolation: ConfigMountKind,
    /// Provider credential env vars owned by this family; union across all families feeds `NAMED_ENV_REMOVE`.
    pub env_remove: &'static [&'static str],
    pub quota_max_age: Duration,
    /// Non-empty only for families with independent per-model-group quota buckets (AGY).
    pub quota_groups: &'static [QuotaGroupSpec],
    /// Whether successful ACP turns may carry `⚠` in-band quota warnings.
    pub in_band_quota_warnings: bool,
    /// Relative capacity multiplier for single-bucket families (or fallback when no group matches).
    pub capacity_factor: f64,
}

/// Result of fetching live quota buckets for an account.
pub struct QuotaReadResult {
    pub outcome: FetchOutcome<Vec<QuotaBucket>>,
    /// Redacted human-readable text (AGY only; stripped by Admin HTTP `sanitize_accounts`).
    pub native: Option<String>,
}

/// Read-, plan-, and probe-only contract for a provider account family.
///
/// Account mutation (add/remove/enable/disable/tag/priority/login) stays human-only outside this
/// trait.
pub trait AccountFamily: Send + Sync {
    fn kind(&self) -> AccountBackend;
    fn spec(&self) -> &'static AccountFamilySpec;

    /// Returns the quota group id for `model_hint` on multi-group families; `None` for single-bucket.
    fn quota_group_for_model(&self, _model_hint: Option<&str>) -> Option<&'static str> {
        None
    }

    /// Parses `(exit_success, redacted_combined_output)` from `status_args` into a `CheckReport`.
    fn parse_status(&self, success: bool, output: &str) -> CheckReport {
        CheckReport {
            logged_in: success,
            detail: output.to_string(),
        }
    }

    /// Extracts `(logged_in, login_expires_at)` for `probe_account_health`. Must discard raw `detail`.
    fn classify_health(&self, logged_in: bool, _detail: &str) -> (bool, Option<u64>) {
        (logged_in, None)
    }

    /// Fetches live quota buckets using typed [`harness_core::error::FetchFailure`] errors.
    fn fetch_quota<'a>(
        &'a self,
        store: &'a AccountStore,
        account: &'a Account,
    ) -> BoxFuture<'a, QuotaReadResult>;
}

macro_rules! register_account_families {
    ($($variant:ident => $impl:path,)*) => {
        /// Provider family an account belongs to.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
        #[serde(rename_all = "lowercase")]
        pub enum AccountBackend {
            $($variant,)*
        }

        static FAMILIES: &[&'static dyn AccountFamily] = &[
            $(&$impl,)*
        ];

        /// Static descriptor and behavior implementation for `backend`.
        pub fn family_for(backend: AccountBackend) -> &'static dyn AccountFamily {
            match backend {
                $(AccountBackend::$variant => &$impl,)*
            }
        }
    };
}

register_account_families! {
    Claude => families::CLAUDE_FAMILY,
    Agy => families::AGY_FAMILY,
    Chatgpt => families::CHATGPT_FAMILY,
}

/// All registered account families in declaration order.
pub fn all_families() -> &'static [&'static dyn AccountFamily] {
    FAMILIES
}

/// Strict case-sensitive ASCII lookup by canonical family id (`"claude"`, `"agy"`, `"chatgpt"`).
pub fn parse_account_family_id(raw: &str) -> Option<AccountBackend> {
    all_families()
        .iter()
        .find(|f| f.spec().id == raw)
        .map(|f| f.kind())
}

/// Deduplicated ordered union of `env_remove` across all registered account families.
pub fn all_named_env_remove() -> &'static [&'static str] {
    static UNION: OnceLock<Vec<&'static str>> = OnceLock::new();
    UNION
        .get_or_init(|| {
            let mut keys = Vec::new();
            for family in all_families() {
                for &key in family.spec().env_remove {
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
            }
            keys
        })
        .as_slice()
}

/// Relative capacity multiplier for `(family, model_hint)` from the S11 family registry.
pub fn quota_capacity_factor(family: AccountBackend, model_hint: Option<&str>) -> f64 {
    let fam = family_for(family);
    let spec = fam.spec();
    if let Some(group_id) = fam.quota_group_for_model(model_hint)
        && let Some(group) = spec.quota_groups.iter().find(|g| g.id == group_id)
    {
        return group.capacity_factor;
    }
    spec.capacity_factor
}

impl AccountBackend {
    /// Account family for a backend preset; `None` when accounts do not apply to it.
    pub fn from_preset(preset: BackendPreset) -> Option<Self> {
        crate::backends::catalog::account_family(preset)
    }

    pub fn label(self) -> &'static str {
        family_for(self).spec().id
    }

    /// Canonical lowercase SQLite text encoding for this account family.
    pub fn as_db_str(self) -> &'static str {
        self.label()
    }

    /// Decodes the exact canonical lowercase SQLite text encoding for an account family.
    pub fn from_db_str(raw: &str) -> Option<Self> {
        parse_account_family_id(raw)
    }

    /// Maximum age of cached quota snapshots before a pre-launch refresh is triggered.
    pub fn quota_max_age(self) -> Duration {
        family_for(self).spec().quota_max_age
    }

    /// Whether adding an account of this family requires local interactive device login
    /// (and therefore cannot be completed remotely, e.g. via Telegram).
    pub fn requires_local_device_login(self) -> bool {
        family_for(self).spec().login_mode == LoginMode::LocalDeviceOnly
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Component;

    use clap::ValueEnum;

    use super::*;

    fn assert_safe_single_component(label: &str, value: &str) {
        assert!(!value.is_empty(), "{label} must not be empty");
        assert!(
            !value.contains('/')
                && !value.contains('\\')
                && !value.contains('\0')
                && value != "."
                && value != "..",
            "{label} `{value}` contains forbidden path syntax"
        );
        let mut components = Path::new(value).components();
        assert!(
            matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none(),
            "{label} `{value}` must be a single normal path component"
        );
    }

    #[test]
    fn family_specs_isolation_paths_are_safe_single_components() {
        for family in all_families() {
            let spec = family.spec();
            assert_safe_single_component(
                &format!("{}.host_dotdir", spec.id),
                spec.isolation.host_dotdir(),
            );
            if let Some(sub) = spec.isolation.home_subdir() {
                assert_safe_single_component(&format!("{}.home_subdir", spec.id), sub);
            }
        }
    }

    #[test]
    fn local_device_only_families_have_empty_remote_login_hosts() {
        for family in all_families() {
            let spec = family.spec();
            if spec.login_mode == LoginMode::LocalDeviceOnly {
                assert!(
                    spec.remote_login_hosts.is_empty(),
                    "{} is LocalDeviceOnly and must have empty remote_login_hosts",
                    spec.id
                );
            } else {
                assert!(
                    !spec.remote_login_hosts.is_empty(),
                    "{} supports remote login and must declare remote_login_hosts",
                    spec.id
                );
                for host in spec.remote_login_hosts {
                    assert!(!host.is_empty(), "{}: empty remote login host", spec.id);
                    assert_eq!(
                        *host,
                        host.to_ascii_lowercase(),
                        "{}: remote login host `{host}` must be lowercase",
                        spec.id
                    );
                    assert!(
                        !host.contains("://")
                            && !host.contains('/')
                            && !host.contains(':')
                            && !host.contains('@')
                            && !host.contains('?')
                            && !host.contains('#')
                            && !host.chars().any(char::is_whitespace),
                        "{}: remote login host `{host}` must be a bare hostname",
                        spec.id
                    );
                }
            }
        }
    }

    #[test]
    fn db_codec_and_registry_parity() {
        let variants = AccountBackend::value_variants();
        assert_eq!(all_families().len(), variants.len());
        let mut ids = BTreeSet::new();
        for (family, &variant) in all_families().iter().zip(variants.iter()) {
            assert_eq!(family.kind(), variant);
            assert_eq!(family_for(variant).kind(), variant);
            assert!(ids.insert(family.spec().id), "duplicate family id");
            assert_eq!(family_for(variant).spec().id, variant.as_db_str());
            assert_eq!(variant.label(), variant.as_db_str());
            assert_eq!(
                AccountBackend::from_db_str(variant.as_db_str()),
                Some(variant)
            );
        }
        for bad in ["CLAUDE", "codex", "", "opencode", " agy "] {
            assert_eq!(
                AccountBackend::from_db_str(bad),
                None,
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn all_named_env_remove_matches_named_env_remove_union() {
        let union = all_named_env_remove();
        assert_eq!(union.len(), 20);
        let unique: BTreeSet<&str> = union.iter().copied().collect();
        assert_eq!(
            unique.len(),
            union.len(),
            "all_named_env_remove contains duplicates"
        );
        assert_eq!(union, super::super::isolation::NAMED_ENV_REMOVE);
    }

    #[test]
    fn family_specs_declare_positive_finite_capacity_factors() {
        for family in all_families() {
            let spec = family.spec();
            assert!(
                spec.capacity_factor.is_finite() && spec.capacity_factor > 0.0,
                "{}: capacity_factor must be finite and > 0.0, got {}",
                spec.id,
                spec.capacity_factor
            );
            for group in spec.quota_groups {
                assert!(
                    group.capacity_factor.is_finite() && group.capacity_factor > 0.0,
                    "{}/{}: capacity_factor must be finite and > 0.0, got {}",
                    spec.id,
                    group.id,
                    group.capacity_factor
                );
            }
        }
        assert!(
            quota_capacity_factor(AccountBackend::Agy, Some("sonnet"))
                < quota_capacity_factor(AccountBackend::Agy, Some("gemini-4-hydrogen"))
        );
        assert_eq!(
            quota_capacity_factor(AccountBackend::Agy, Some("gemini-4-hydrogen")),
            1.0
        );
        assert_eq!(
            quota_capacity_factor(AccountBackend::Claude, Some("sonnet")),
            1.0
        );
        assert_eq!(
            quota_capacity_factor(AccountBackend::Chatgpt, Some("gpt-6.2-sol")),
            1.0
        );
        assert_eq!(
            quota_capacity_factor(AccountBackend::Agy, Some("sonnet")),
            0.25
        );
    }
}
