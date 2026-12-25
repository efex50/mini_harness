//! Account selection: pinned accounts, sticky session bindings and rotation strategies.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use super::usage::{
    QuotaWindows, exhausted_accounts, fresh_quota_scores_for_model, fresh_quota_windows_for_model,
    windows_at,
};
use super::weight::{
    CacheRobinSettings, account_weight_with_capacity, build_pool_view, is_reserve, weighted_cap,
    weighted_rendezvous_score,
};
use super::{Account, AccountBackend, AccountStore, AffinityEntry, STATE_FILE, State, now_secs};
use crate::config::BackendPreset;

const MAX_SESSIONS: usize = 2000;

/// Live lease counts keyed by store root and account name.
type InFlight = BTreeMap<(PathBuf, String), usize>;
/// In-process active lease counts keyed by store root and affinity key.
pub type AffinityLiveMap = BTreeMap<(PathBuf, String), usize>;

static IN_FLIGHT: Mutex<InFlight> = Mutex::new(BTreeMap::new());
/// In-process active lease counts per `(store_root, affinity_key)` for [`AccountStrategy::CacheRobin`].
pub static AFFINITY_LIVE: Mutex<AffinityLiveMap> = Mutex::new(BTreeMap::new());

/// How [`AccountStrategy::CacheRobin`] handles a `parent_account` affinity hint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParentAccountPolicy {
    /// Inherit the parent account only while both its 5h and 7d remaining quota fractions are at
    /// least `parent_affinity_min_quota_pct`; otherwise fall back to normal `cache_robin`.
    #[default]
    Auto,
    /// Stick to the parent account whenever it is an eligible non-reserve-blocked candidate.
    Parent,
    /// Ignore the parent hint and route via normal weighted `cache_robin`.
    Spread,
}

impl ParentAccountPolicy {
    /// Parses a parent-account routing policy (`"auto"`, `"parent"`, or `"spread"`).
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "parent" => Ok(Self::Parent),
            "spread" => Ok(Self::Spread),
            other => {
                bail!("unknown account_policy `{other}` (expected 'auto', 'parent', or 'spread')")
            }
        }
    }
}

impl fmt::Display for ParentAccountPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Parent => "parent",
            Self::Spread => "spread",
        })
    }
}

tokio::task_local! {
    /// Account name of the parent ACP session spawning a child run (`CacheRobin` inheritance).
    static CURRENT_PARENT_ACCOUNT: Option<String>;
    /// Parent-account routing policy for the active launch (`Auto` when unset).
    static CURRENT_PARENT_ACCOUNT_POLICY: ParentAccountPolicy;
    /// Account names excluded during an active quota-failover retry (`with_excluded_accounts`).
    static CURRENT_EXCLUDE_ACCOUNTS: Vec<String>;
}

/// Runs `fut` with `exclude` accounts skipped by [`super::plan_account_launch`] / [`super::plan_account_launch_with_store`].
pub async fn with_excluded_accounts<F: std::future::Future>(
    exclude: Vec<String>,
    fut: F,
) -> F::Output {
    CURRENT_EXCLUDE_ACCOUNTS.scope(exclude, fut).await
}

/// Excluded accounts from the active task scope (empty when unset).
pub fn current_excluded_accounts() -> Vec<String> {
    CURRENT_EXCLUDE_ACCOUNTS
        .try_with(Clone::clone)
        .unwrap_or_default()
}

/// Runs `fut` with `account` visible as the parent account for [`AccountStrategy::CacheRobin`].
pub async fn with_parent_account<F: std::future::Future>(
    account: Option<String>,
    fut: F,
) -> F::Output {
    CURRENT_PARENT_ACCOUNT.scope(account, fut).await
}

/// Runs `fut` with `policy` active for [`AccountStrategy::CacheRobin`] parent-account routing.
pub async fn with_parent_account_policy<F: std::future::Future>(
    policy: ParentAccountPolicy,
    fut: F,
) -> F::Output {
    CURRENT_PARENT_ACCOUNT_POLICY.scope(policy, fut).await
}

/// Active parent-account policy from the task scope (`Auto` when unset).
pub fn current_parent_account_policy() -> ParentAccountPolicy {
    CURRENT_PARENT_ACCOUNT_POLICY
        .try_with(|p| *p)
        .unwrap_or_default()
}

/// Parent account from the active task scope, falling back to `MH_ACCOUNT` in the environment.
pub fn current_parent_account() -> Option<String> {
    if let Some(acc) = CURRENT_PARENT_ACCOUNT.try_with(Clone::clone).ok().flatten() {
        let trimmed = acc.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    std::env::var("MH_ACCOUNT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn in_flight() -> MutexGuard<'static, InFlight> {
    IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn affinity_live() -> MutexGuard<'static, AffinityLiveMap> {
    AFFINITY_LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Number of active in-process leases currently held for `affinity_key` in `store`.
pub fn affinity_live_count(store: &AccountStore, affinity_key: &str) -> usize {
    let key = (store.root().to_path_buf(), affinity_key.to_string());
    affinity_live().get(&key).copied().unwrap_or(0)
}

/// Number of active in-process leases currently held for `account` in `store`.
pub fn in_flight_count(store: &AccountStore, account: &str) -> usize {
    flight_count(&in_flight(), store, account)
}

fn flight_key(store: &AccountStore, name: &str) -> (PathBuf, String) {
    (store.root().to_path_buf(), name.to_string())
}

fn flight_count(map: &InFlight, store: &AccountStore, name: &str) -> usize {
    map.get(&flight_key(store, name)).copied().unwrap_or(0)
}

/// How an account is chosen when several are eligible.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountStrategy {
    /// First eligible account in registry order.
    Failover,
    /// Fewest in-flight launches, then fewest tokens in the last 5 hours.
    LeastLoaded,
    /// Rotates through eligible accounts.
    RoundRobin,
    /// Most remaining provider quota first (cached snapshot; 5-point buckets), then fewest
    /// in-flight launches, then priority.
    HighestQuota,
    /// Sticky project+model affinity with sliding TTL. By default (weighted) cold keys are placed by
    /// weighted Rendezvous hashing over a pool of healthy non-reserve accounts, where an account's
    /// weight combines its priority, remaining 5h/7d quota and 7d-reset urgency; reserve accounts
    /// (high priority number) are only used when nothing else is healthy. Overload spills to the
    /// next weighted Rendezvous choice (per-account capacity scales with weight) and failure,
    /// low quota or a freed-up reserve migrates the binding permanently. With
    /// `cache_robin.weighted = false` it falls back to the legacy round-robin cold allocation with
    /// unweighted Rendezvous spillover.
    #[default]
    #[serde(alias = "sticky_robin")]
    CacheRobin,
}

impl AccountStrategy {
    /// Canonical snake_case identifier of this strategy.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Failover => "failover",
            Self::LeastLoaded => "least_loaded",
            Self::RoundRobin => "round_robin",
            Self::HighestQuota => "highest_quota",
            Self::CacheRobin => "cache_robin",
        }
    }

    /// Whether this strategy benefits from refreshing stale `quota.json` snapshots before
    /// selecting an account.
    pub const fn uses_quota_refresh(self) -> bool {
        matches!(self, Self::Failover | Self::HighestQuota | Self::CacheRobin)
    }
}

/// Canonical list of all supported account selection strategies.
pub const ACCOUNT_STRATEGIES: &[&str] = &[
    "failover",
    "least_loaded",
    "round_robin",
    "highest_quota",
    "cache_robin",
];

impl fmt::Display for AccountStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AccountStrategy {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "failover" => Ok(Self::Failover),
            "least_loaded" | "least-loaded" => Ok(Self::LeastLoaded),
            "round_robin" | "round-robin" => Ok(Self::RoundRobin),
            "highest_quota" | "highest-quota" => Ok(Self::HighestQuota),
            "cache_robin" | "cache-robin" | "sticky_robin" | "sticky-robin" => Ok(Self::CacheRobin),
            other => bail!(
                "unknown account strategy `{other}` (expected failover, least_loaded, round_robin, highest_quota, or cache_robin)"
            ),
        }
    }
}

/// Optional routing context passed to [`select_with_hint`] for [`AccountStrategy::CacheRobin`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AffinityHint {
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub parent_account: Option<String>,
}

/// Tuning parameters for [`AccountStrategy::CacheRobin`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheRobinTuning {
    /// Sliding window (seconds) during which an idle affinity binding stays sticky.
    pub ttl_secs: u64,
    /// Minimum per-account in-flight capacity before spillover triggers.
    pub min_cap: usize,
    /// Multiplier applied to `(L + 1) / n` when computing dynamic overload capacity.
    pub overload_factor: f64,
    /// Remaining quota percentage below which an account is treated as low-quota.
    pub low_quota_pct: f64,
    /// Weighted routing (priority x quota x urgency, reserves); `false` = legacy round-robin.
    pub weighted: bool,
    /// Strength of the 7d-reset urgency boost (`0.0` disables it).
    pub urgency_alpha: f64,
    /// Reference burn rate in percent of quota per hour (an even weekly pace is `100 / 168`).
    pub reference_burn_pct_per_hour: f64,
    /// Accounts with `priority >=` this value are reserves.
    pub reserve_priority: i32,
    /// Minimum 5h and 7d remaining quota percentage required for automatic parent-account
    /// inheritance (`auto` policy).
    pub parent_affinity_min_quota_pct: f64,
}

impl Default for CacheRobinTuning {
    fn default() -> Self {
        Self::from_settings(&CacheRobinSettings::default())
    }
}

impl CacheRobinTuning {
    /// Tuning from persisted settings; the non-persisted fields keep their defaults.
    pub fn from_settings(s: &CacheRobinSettings) -> Self {
        Self {
            ttl_secs: 300,
            min_cap: 4,
            overload_factor: 1.25,
            low_quota_pct: LOW_WATERMARK,
            weighted: s.weighted,
            urgency_alpha: f64::from(s.urgency_alpha_pct.min(400)) / 100.0,
            reference_burn_pct_per_hour: 100.0 / f64::from(s.urgency_reference_hours.max(1)),
            reserve_priority: s.reserve_priority,
            parent_affinity_min_quota_pct: f64::from(s.parent_affinity_min_quota_pct.min(100)),
        }
    }

    /// Tuning from the host `settings.json`; always the defaults under `cfg!(test)` so unit tests
    /// never read host files.
    pub fn effective() -> Self {
        if cfg!(test) {
            return Self::default();
        }
        Self::from_settings(&crate::settings::load_settings().cache_robin)
    }
}

/// 64-bit FNV-1a hash used for deterministic project affinity keys.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Coarse model family label used in [`AccountStrategy::CacheRobin`] affinity keys.
pub fn model_class(model: Option<&str>) -> &'static str {
    let Some(raw) = model.map(str::trim).filter(|s| !s.is_empty()) else {
        return "default";
    };
    let lower = raw.to_ascii_lowercase();
    if lower == "default" {
        return "default";
    }
    if lower.contains("opus") {
        "opus"
    } else if lower.contains("sonnet") {
        "sonnet"
    } else if lower.contains("haiku") {
        "haiku"
    } else if lower.contains("neon") {
        "neon"
    } else if lower.contains("helium") {
        "helium"
    } else if lower.contains("hydrogen") {
        "hydrogen"
    } else if lower.contains("flash") {
        "flash"
    } else if lower.contains("carbon") {
        "carbon"
    } else if lower.contains("argon") {
        "argon"
    } else if lower.contains("gpt") {
        "gpt"
    } else {
        "default"
    }
}

/// Canonical affinity key `"{family}:{model_class}:{fnv1a64(canonical_or_raw_cwd)}"`.
pub fn affinity_key(family: AccountBackend, hint: Option<&AffinityHint>) -> String {
    let model = hint.and_then(|h| h.model.as_deref());
    let cwd_bytes: Vec<u8> = match hint.and_then(|h| h.cwd.as_deref()) {
        Some(path) => {
            let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            resolved.into_os_string().into_encoded_bytes()
        }
        None => Vec::new(),
    };
    format!(
        "{}:{}:{:016x}",
        family.label(),
        model_class(model),
        fnv1a64(&cwd_bytes)
    )
}

fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x
}

pub(super) fn rendezvous_score(affinity_key: &str, account_name: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in affinity_key.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(0x0100_0000_01b3);
    for &b in account_name.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    mix64(hash)
}

/// Quota share below which an account is only used when nothing better is known.
const LOW_WATERMARK: f64 = 10.0;
/// Width of one quota bucket in percentage points; avoids flapping between close accounts.
const QUOTA_QUANTUM: f64 = 5.0;

/// Counts one in-flight launch of an account until dropped.
#[derive(Debug)]
pub struct AccountLease {
    key: (PathBuf, String),
    affinity_key: Option<(PathBuf, String)>,
}

impl Drop for AccountLease {
    fn drop(&mut self) {
        {
            let mut map = in_flight();
            let remaining = map.get(&self.key).copied().unwrap_or(0);
            if remaining > 1 {
                map.insert(self.key.clone(), remaining - 1);
            } else {
                map.remove(&self.key);
            }
        }
        if let Some(akey) = &self.affinity_key {
            let mut live = affinity_live();
            let remaining = live.get(akey).copied().unwrap_or(0);
            if remaining > 1 {
                live.insert(akey.clone(), remaining - 1);
            } else {
                live.remove(akey);
            }
        }
    }
}

/// Availability of an account family based on enabled and non-cooling accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FamilyHealth {
    Ready,
    Cooling {
        reset_in_secs: u64,
    },
    /// At least one enabled, non-cooling account exists, but its fresh cached quota for the
    /// requested model bucket is exhausted (`< 1%`).
    Exhausted,
    Disabled,
}

/// Active cooldown expiry (`> now`) for `account` under an optional `model_hint`.
///
/// Account-wide cooldowns apply to every model. For `agy`, per-group cooldowns (`gemini` vs
/// `claude/gpt`) apply only to models in that group; with `model_hint == None` an `agy` account
/// counts as cooling only when both independent groups are cooling.
pub(super) fn active_cooldown_for_model(
    account: &Account,
    state: &State,
    now: u64,
    model_hint: Option<&str>,
) -> Option<u64> {
    let account_cd = state
        .cooldowns
        .get(&account.name)
        .copied()
        .filter(|&t| t > now);
    let family = super::family_for(account.backend);
    let groups = family.spec().quota_groups;
    if groups.is_empty() {
        return account_cd;
    }
    let group_cd = match model_hint.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => family.quota_group_for_model(Some(m)).and_then(|group| {
            let key = format!("{}:{group}", account.name);
            state
                .model_cooldowns
                .get(&key)
                .copied()
                .filter(|&t| t > now)
        }),
        None => {
            let mut min_cd: Option<u64> = None;
            for group in groups {
                let key = format!("{}:{}", account.name, group.id);
                match state
                    .model_cooldowns
                    .get(&key)
                    .copied()
                    .filter(|&t| t > now)
                {
                    Some(t) => min_cd = Some(min_cd.map_or(t, |cur| cur.min(t))),
                    None => {
                        min_cd = None;
                        break;
                    }
                }
            }
            min_cd
        }
    };
    match (account_cd, group_cd) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

pub(super) fn is_account_usable(
    account: &Account,
    state: &State,
    now: u64,
    exclude: &[String],
) -> bool {
    is_account_usable_for_model(account, state, now, exclude, None)
}

pub(super) fn is_account_usable_for_model(
    account: &Account,
    state: &State,
    now: u64,
    exclude: &[String],
    model_hint: Option<&str>,
) -> bool {
    account.enabled
        && !exclude.contains(&account.name)
        && active_cooldown_for_model(account, state, now, model_hint).is_none()
}

/// Reports whether `family` has a usable account, is cooling down, or has all accounts disabled.
///
/// A family with zero registered accounts is `FamilyHealth::Ready` (normal default login).
pub fn family_health(store: &AccountStore, family: AccountBackend) -> FamilyHealth {
    let Ok(accounts) = store.list() else {
        return FamilyHealth::Ready;
    };
    let Ok(state) = store.load::<State>(STATE_FILE) else {
        return FamilyHealth::Ready;
    };
    let family_accounts: Vec<&Account> = accounts.iter().filter(|a| a.backend == family).collect();
    if family_accounts.is_empty() {
        return FamilyHealth::Ready;
    }
    let now = now_secs();
    if family_accounts
        .iter()
        .any(|a| is_account_usable(a, &state, now, &[]))
    {
        return FamilyHealth::Ready;
    }
    let earliest = family_accounts
        .iter()
        .filter(|a| a.enabled)
        .filter_map(|a| active_cooldown_for_model(a, &state, now, None))
        .min();
    if let Some(reset) = earliest {
        return FamilyHealth::Cooling {
            reset_in_secs: reset.saturating_sub(now),
        };
    }
    FamilyHealth::Disabled
}

/// Model- and quota-aware health of `family`: checks enabled state, account/group cooldowns, and
/// fresh cached quota exhaustion for `model_hint`.
///
/// A family with zero registered accounts returns `FamilyHealth::Ready` (host default login).
pub fn family_health_for_model(
    store: &AccountStore,
    family: AccountBackend,
    model_hint: Option<&str>,
) -> FamilyHealth {
    let Ok(accounts) = store.list() else {
        return FamilyHealth::Ready;
    };
    let Ok(state) = store.load::<State>(STATE_FILE) else {
        return FamilyHealth::Ready;
    };
    let family_accounts: Vec<&Account> = accounts.iter().filter(|a| a.backend == family).collect();
    if family_accounts.is_empty() {
        return FamilyHealth::Ready;
    }
    let now = now_secs();
    let exhausted = exhausted_accounts(store, now, model_hint);
    let usable: Vec<&Account> = family_accounts
        .iter()
        .copied()
        .filter(|a| is_account_usable_for_model(a, &state, now, &[], model_hint))
        .collect();
    if usable.iter().any(|a| !exhausted.contains(&a.name)) {
        return FamilyHealth::Ready;
    }
    let earliest = family_accounts
        .iter()
        .filter(|a| a.enabled)
        .filter_map(|a| active_cooldown_for_model(a, &state, now, model_hint))
        .min();
    if !usable.is_empty() {
        return FamilyHealth::Exhausted;
    }
    if let Some(reset) = earliest {
        return FamilyHealth::Cooling {
            reset_in_secs: reset.saturating_sub(now),
        };
    }
    FamilyHealth::Disabled
}

/// Model- and quota-aware health of one pinned `account_name` in `family`.
pub fn account_health_for_model(
    store: &AccountStore,
    family: AccountBackend,
    account_name: &str,
    model_hint: Option<&str>,
) -> FamilyHealth {
    let Ok(Some(account)) = store.get(account_name) else {
        return FamilyHealth::Disabled;
    };
    if !account.enabled || account.backend != family {
        return FamilyHealth::Disabled;
    }
    let Ok(state) = store.load::<State>(STATE_FILE) else {
        return FamilyHealth::Ready;
    };
    let now = now_secs();
    if let Some(reset) = active_cooldown_for_model(&account, &state, now, model_hint) {
        return FamilyHealth::Cooling {
            reset_in_secs: reset.saturating_sub(now),
        };
    }
    if exhausted_accounts(store, now, model_hint).contains(account_name) {
        return FamilyHealth::Exhausted;
    }
    FamilyHealth::Ready
}

/// Chosen account and, when there is one, the lease that marks it in use.
#[derive(Debug)]
pub struct Selection {
    pub account: Option<Account>,
    pub lease: Option<AccountLease>,
}

/// Chooses the account for a launch of `backend`.
///
/// `pinned` must be used when given. A `resume_session` bound to an account keeps that account
/// even when it is cooling down. Otherwise `strategy` picks among enabled, non-cooling accounts
/// not in `exclude`. Backends without an account family get no account.
pub fn select(
    store: &AccountStore,
    backend: BackendPreset,
    pinned: Option<&str>,
    resume_session: Option<&str>,
    strategy: AccountStrategy,
    exclude: &[String],
) -> anyhow::Result<Selection> {
    select_with_hint(
        store,
        backend,
        pinned,
        resume_session,
        strategy,
        exclude,
        None,
    )
}

/// Like [`select`], passing optional project/model/parent affinity context for
/// [`AccountStrategy::CacheRobin`].
pub fn select_with_hint(
    store: &AccountStore,
    backend: BackendPreset,
    pinned: Option<&str>,
    resume_session: Option<&str>,
    strategy: AccountStrategy,
    exclude: &[String],
    hint: Option<&AffinityHint>,
) -> anyhow::Result<Selection> {
    select_at(
        store,
        backend,
        pinned,
        resume_session,
        strategy,
        exclude,
        hint,
        now_secs(),
        CacheRobinTuning::effective(),
    )
}

/// Like [`select_with_hint`], using explicit [`CacheRobinTuning`] parameters.
#[allow(clippy::too_many_arguments)]
pub fn select_with_tuning(
    store: &AccountStore,
    backend: BackendPreset,
    pinned: Option<&str>,
    resume_session: Option<&str>,
    strategy: AccountStrategy,
    exclude: &[String],
    hint: Option<&AffinityHint>,
    tuning: CacheRobinTuning,
) -> anyhow::Result<Selection> {
    select_with_policy(
        store,
        backend,
        pinned,
        resume_session,
        strategy,
        exclude,
        hint,
        tuning,
        current_parent_account_policy(),
    )
}

/// Like [`select_with_tuning`], with an explicit [`ParentAccountPolicy`] override.
#[allow(clippy::too_many_arguments)]
pub fn select_with_policy(
    store: &AccountStore,
    backend: BackendPreset,
    pinned: Option<&str>,
    resume_session: Option<&str>,
    strategy: AccountStrategy,
    exclude: &[String],
    hint: Option<&AffinityHint>,
    tuning: CacheRobinTuning,
    policy: ParentAccountPolicy,
) -> anyhow::Result<Selection> {
    select_at_with_policy(
        store,
        backend,
        pinned,
        resume_session,
        strategy,
        exclude,
        hint,
        now_secs(),
        tuning,
        policy,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn select_at(
    store: &AccountStore,
    backend: BackendPreset,
    pinned: Option<&str>,
    resume_session: Option<&str>,
    strategy: AccountStrategy,
    exclude: &[String],
    hint: Option<&AffinityHint>,
    now: u64,
    tuning: CacheRobinTuning,
) -> anyhow::Result<Selection> {
    select_at_with_policy(
        store,
        backend,
        pinned,
        resume_session,
        strategy,
        exclude,
        hint,
        now,
        tuning,
        current_parent_account_policy(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn select_at_with_policy(
    store: &AccountStore,
    backend: BackendPreset,
    pinned: Option<&str>,
    resume_session: Option<&str>,
    strategy: AccountStrategy,
    exclude: &[String],
    hint: Option<&AffinityHint>,
    now: u64,
    tuning: CacheRobinTuning,
    policy: ParentAccountPolicy,
) -> anyhow::Result<Selection> {
    let Some(family) = AccountBackend::from_preset(backend) else {
        if let Some(name) = pinned {
            bail!("account `{name}` cannot be used with backend `{backend}`");
        }
        return Ok(Selection {
            account: None,
            lease: None,
        });
    };
    let accounts = store.list()?;
    let state: State = store.load(STATE_FILE)?;
    let model_hint = hint.and_then(|h| h.model.as_deref());
    // Pure file read of the cached quota snapshot; done before any lock is taken.
    let exhausted = exhausted_accounts(store, now, model_hint);
    let mut rebind_exclude: Option<Vec<String>> = None;

    if let Some(session) = resume_session {
        let bound = state
            .sessions
            .iter()
            .find(|(id, _)| id.as_str() == session)
            .map(|(_, name)| name.clone());
        if let Some(name) = bound {
            let account = accounts.iter().find(|a| a.name == name).with_context(|| {
                format!("session is bound to account `{name}`, which no longer exists")
            })?;
            // Cross-backend resume (e.g. `-r <agy-session> --backend claude`): the old session's
            // account belongs to another backend family, so ignore its binding and select an
            // account for the requested family; the ACP layer replays history onto a fresh session.
            if account.backend == family {
                if !account.enabled {
                    bail!("session is bound to account `{name}`, which is disabled");
                }
                if pinned.is_some_and(|p| p != name) {
                    bail!("session is bound to account `{name}`, not the requested account");
                }
                // An unpinned resume leaves a cooling or exhausted account when a healthy account
                // of the same family exists; the ACP layer replays the history onto it.
                if pinned.is_none() {
                    let cooling =
                        active_cooldown_for_model(account, &state, now, model_hint).is_some();
                    if cooling || exhausted.contains(&name) {
                        let family_all: Vec<&Account> =
                            accounts.iter().filter(|a| a.backend == family).collect();
                        let mut excluded = exclude.to_vec();
                        excluded.push(name.clone());
                        if let Ok(alternatives) = usable_candidates(
                            family,
                            &family_all,
                            &state,
                            now,
                            &excluded,
                            &exhausted,
                            model_hint,
                        ) && !exhausted.contains(&alternatives[0].name)
                        {
                            rebind_exclude = Some(excluded);
                        }
                    }
                }
                if rebind_exclude.is_none() {
                    return Ok(take_lease(
                        &mut in_flight(),
                        None,
                        store,
                        account.clone(),
                        None,
                    ));
                }
            }
        }
    }
    let exclude: &[String] = rebind_exclude.as_deref().unwrap_or(exclude);

    if let Some(name) = pinned {
        let account = accounts
            .iter()
            .find(|a| a.name == name)
            .with_context(|| format!("unknown account `{name}`"))?;
        if account.backend != family {
            bail!("account `{name}` is not a {} account", family.label());
        }
        if !account.enabled {
            bail!("account `{name}` is disabled");
        }
        return Ok(take_lease(
            &mut in_flight(),
            None,
            store,
            account.clone(),
            None,
        ));
    }

    let family_accounts: Vec<&Account> = accounts.iter().filter(|a| a.backend == family).collect();
    if family_accounts.is_empty() {
        return Ok(Selection {
            account: None,
            lease: None,
        });
    }

    let candidates = usable_candidates(
        family,
        &family_accounts,
        &state,
        now,
        exclude,
        &exhausted,
        model_hint,
    )?;

    // Read before taking the in-flight lock so the two locks are never nested.
    let quota_scores = match strategy {
        AccountStrategy::HighestQuota | AccountStrategy::CacheRobin => {
            fresh_quota_scores_for_model(store, now, model_hint)
        }
        _ => BTreeMap::new(),
    };
    let quota_windows = if strategy == AccountStrategy::CacheRobin {
        fresh_quota_windows_for_model(store, now, model_hint)
    } else {
        BTreeMap::new()
    };
    let mut map = in_flight();
    if strategy == AccountStrategy::CacheRobin {
        return select_cache_robin(
            store,
            family,
            &family_accounts,
            exclude,
            hint,
            now,
            tuning,
            policy,
            &quota_scores,
            &quota_windows,
            &exhausted,
            &mut map,
        );
    }
    let chosen = match strategy {
        AccountStrategy::Failover => candidates[0],
        AccountStrategy::HighestQuota => {
            let key = |a: &Account| {
                let score = quota_scores.get(&a.name).copied();
                let tier = match score {
                    Some(s) if s >= LOW_WATERMARK => 0u8,
                    None => 1,
                    Some(_) => 2,
                };
                let bucket = score.map_or(0, |s| (s / QUOTA_QUANTUM).floor() as i64);
                let load = flight_count(&map, store, &a.name);
                (tier, Reverse(bucket), load, a.priority, a.name.clone())
            };
            candidates
                .iter()
                .copied()
                .min_by_key(|a| key(a))
                .unwrap_or(candidates[0])
        }
        AccountStrategy::LeastLoaded => {
            let mut best: Option<((usize, u64), &Account)> = None;
            for &account in &candidates {
                let [window, ..] = windows_at(store, &account.name, now)?;
                let load = flight_count(&map, store, &account.name);
                let key = (load, window.input + window.output);
                if best.is_none_or(|(best_key, _)| key < best_key) {
                    best = Some((key, account));
                }
            }
            best.map_or(candidates[0], |(_, account)| account)
        }
        AccountStrategy::RoundRobin => {
            let _guard = store.lock()?;
            let mut fresh: State = store.load(STATE_FILE)?;
            let counter = fresh
                .round_robin
                .entry(family.label().to_string())
                .or_insert(0);
            let index = *counter;
            *counter = counter.wrapping_add(1);
            store.save(STATE_FILE, &fresh)?;
            candidates[(index % candidates.len() as u64) as usize]
        }
        AccountStrategy::CacheRobin => unreachable!("handled above"),
    };
    Ok(take_lease(&mut map, None, store, chosen.clone(), None))
}

pub(super) fn usable_candidates<'a>(
    family: AccountBackend,
    family_accounts: &[&'a Account],
    state: &State,
    now: u64,
    exclude: &[String],
    exhausted: &BTreeSet<String>,
    model_hint: Option<&str>,
) -> anyhow::Result<Vec<&'a Account>> {
    let mut candidates: Vec<&Account> = family_accounts
        .iter()
        .copied()
        .filter(|a| is_account_usable_for_model(a, state, now, exclude, model_hint))
        .collect();
    // Every strategy follows the human-set order: priority first, then name.
    candidates.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
    // Skip accounts known to be out of quota while at least one healthy account remains.
    if candidates.iter().any(|a| !exhausted.contains(&a.name)) {
        candidates.retain(|a| !exhausted.contains(&a.name));
    }
    if candidates.is_empty() {
        let earliest = family_accounts
            .iter()
            .filter(|a| a.enabled && !exclude.contains(&a.name))
            .filter_map(|a| active_cooldown_for_model(a, state, now, model_hint))
            .min();
        if let Some(reset) = earliest {
            bail!(
                "all {} accounts are unavailable; earliest cooldown reset at unix {reset} (in {}s)",
                family.label(),
                reset - now
            );
        }
        bail!("no enabled {} account is available", family.label());
    }
    Ok(candidates)
}

pub(super) fn is_healthy_quota(
    account_name: &str,
    quota_scores: &BTreeMap<String, f64>,
    low_quota_pct: f64,
) -> bool {
    quota_scores
        .get(account_name)
        .is_none_or(|&pct| pct >= low_quota_pct)
}

/// True when `account_name`'s cached 5h and 7d quota fractions are both at least `min_quota_pct`
/// (unknown snapshots or unknown windows count as comfortable, matching `weight::quota_factor`).
pub(super) fn is_comfortable_parent_quota(
    account_name: &str,
    quota_windows: &BTreeMap<String, QuotaWindows>,
    min_quota_pct: f64,
) -> bool {
    let Some(windows) = quota_windows.get(account_name) else {
        return true;
    };
    let ok = |pct: Option<f64>| {
        pct.filter(|p| p.is_finite())
            .is_none_or(|p| p >= min_quota_pct)
    };
    ok(windows.q5h) && ok(windows.q7d)
}

/// Checks whether `account` still has comfortable quota (both 5h and 7d >= `min_quota_pct`) in
/// `store` for optional `model`. Missing snapshots or unknown windows return `true`.
pub fn parent_account_is_comfortable(
    store: &AccountStore,
    account: &str,
    model: Option<&str>,
    min_quota_pct: f64,
) -> bool {
    let now = now_secs();
    if exhausted_accounts(store, now, model).contains(account) {
        return false;
    }
    let quota_windows = fresh_quota_windows_for_model(store, now, model);
    is_comfortable_parent_quota(account, &quota_windows, min_quota_pct)
}

fn compute_cap(total_in_flight: usize, eligible_count: usize, tuning: CacheRobinTuning) -> usize {
    let n = eligible_count.max(1) as f64;
    let l = total_in_flight as f64;
    let factor = if tuning.overload_factor.is_finite() && tuning.overload_factor > 0.0 {
        tuning.overload_factor
    } else {
        1.25
    };
    let scaled = (factor * (l + 1.0) / n).ceil();
    let scaled_usize = if scaled.is_finite() && scaled > 0.0 {
        scaled as usize
    } else {
        1
    };
    tuning.min_cap.max(scaled_usize).max(1)
}

fn pick_rendezvous<'a>(pool: &[&'a Account], affinity_key: &str) -> Option<&'a Account> {
    pool.iter().copied().max_by_key(|a| {
        (
            rendezvous_score(affinity_key, &a.name),
            Reverse(a.priority),
            Reverse(a.name.clone()),
        )
    })
}

fn spillover_if_overloaded<'a>(
    primary: &'a Account,
    candidates: &[&'a Account],
    healthy_candidates: &[&'a Account],
    map: &InFlight,
    store: &AccountStore,
    affinity_key: &str,
    cap: usize,
) -> &'a Account {
    if flight_count(map, store, &primary.name) < cap {
        return primary;
    }
    let healthy_below: Vec<&Account> = healthy_candidates
        .iter()
        .copied()
        .filter(|a| a.name != primary.name && flight_count(map, store, &a.name) < cap)
        .collect();
    if let Some(best) = pick_rendezvous(&healthy_below, affinity_key) {
        return best;
    }
    let any_below: Vec<&Account> = candidates
        .iter()
        .copied()
        .filter(|a| a.name != primary.name && flight_count(map, store, &a.name) < cap)
        .collect();
    pick_rendezvous(&any_below, affinity_key).unwrap_or(primary)
}

fn gc_affinity(
    affinity: &mut BTreeMap<String, AffinityEntry>,
    store: &AccountStore,
    live: &AffinityLiveMap,
    now: u64,
    ttl_secs: u64,
) -> bool {
    let before = affinity.len();
    let root = store.root().to_path_buf();
    affinity.retain(|k, entry| {
        let within_ttl = now.saturating_sub(entry.last_used_at) <= ttl_secs;
        let has_live = live.get(&(root.clone(), k.clone())).copied().unwrap_or(0) > 0;
        within_ttl || has_live
    });
    affinity.len() != before
}

#[allow(clippy::too_many_arguments)]
fn select_cache_robin(
    store: &AccountStore,
    family: AccountBackend,
    family_accounts: &[&Account],
    exclude: &[String],
    hint: Option<&AffinityHint>,
    now: u64,
    tuning: CacheRobinTuning,
    policy: ParentAccountPolicy,
    quota_scores: &BTreeMap<String, f64>,
    quota_windows: &BTreeMap<String, QuotaWindows>,
    exhausted: &BTreeSet<String>,
    map: &mut InFlight,
) -> anyhow::Result<Selection> {
    // Strict lock order: IN_FLIGHT -> AFFINITY_LIVE -> store.lock().
    let mut live = affinity_live();
    let _guard = store.lock()?;
    let mut fresh: State = store.load(STATE_FILE)?;
    let model_hint = hint.and_then(|h| h.model.as_deref());
    let candidates = usable_candidates(
        family,
        family_accounts,
        &fresh,
        now,
        exclude,
        exhausted,
        model_hint,
    )?;
    let key = affinity_key(family, hint);

    // Subagent / child inheritance:
    // - `Spread`: ignore the parent hint and route via normal `cache_robin`.
    // - `Auto` (default): inherit the parent account only when not reserve-blocked and both its 5h
    //   and 7d quota fractions are >= `parent_affinity_min_quota_pct`.
    // - `Parent`: inherit the parent account while eligible (and not reserve-blocked).
    if policy != ParentAccountPolicy::Spread
        && let Some(parent_name) = hint
            .and_then(|h| h.parent_account.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && let Some(&parent_acct) = candidates.iter().find(|a| a.name == parent_name)
    {
        let reserve_blocked = is_reserve(parent_acct.priority, &tuning)
            && candidates.iter().any(|a| {
                !is_reserve(a.priority, &tuning)
                    && is_healthy_quota(&a.name, quota_scores, tuning.low_quota_pct)
            });
        let quota_ok = match policy {
            ParentAccountPolicy::Auto => is_comfortable_parent_quota(
                &parent_acct.name,
                quota_windows,
                tuning.parent_affinity_min_quota_pct,
            ),
            ParentAccountPolicy::Parent => true,
            ParentAccountPolicy::Spread => false,
        };
        if !reserve_blocked && quota_ok {
            let live_key = fresh
                .affinity
                .get(&key)
                .is_some_and(|e| e.account == parent_acct.name)
                .then_some(key.as_str());
            return Ok(take_lease(
                map,
                Some(&mut *live),
                store,
                parent_acct.clone(),
                live_key,
            ));
        }
    }

    let gc_changed = gc_affinity(&mut fresh.affinity, store, &live, now, tuning.ttl_secs);
    if tuning.weighted {
        let capacity = super::quota_capacity_factor(family, model_hint);
        return select_weighted(
            store,
            &candidates,
            &mut fresh,
            &key,
            now,
            tuning,
            capacity,
            quota_scores,
            quota_windows,
            gc_changed,
            map,
            &mut live,
        );
    }
    let healthy_candidates: Vec<&Account> = candidates
        .iter()
        .copied()
        .filter(|a| is_healthy_quota(&a.name, quota_scores, tuning.low_quota_pct))
        .collect();
    let healthy_pool: &[&Account] = if healthy_candidates.is_empty() {
        &candidates
    } else {
        &healthy_candidates
    };

    let total_in_flight: usize = candidates
        .iter()
        .map(|a| flight_count(map, store, &a.name))
        .sum();
    let cap = compute_cap(total_in_flight, candidates.len(), tuning);

    match fresh.affinity.get(&key).cloned() {
        None => {
            // Cold/new (or expired with no live leases): allocate fairly via RR_next.
            let counter = fresh
                .round_robin
                .entry(family.label().to_string())
                .or_insert(0);
            let index = *counter;
            *counter = counter.wrapping_add(1);
            let primary = healthy_pool[(index % healthy_pool.len() as u64) as usize];
            fresh.affinity.insert(
                key.clone(),
                AffinityEntry {
                    account: primary.name.clone(),
                    last_used_at: now,
                },
            );
            store.save(STATE_FILE, &fresh)?;
            let chosen = spillover_if_overloaded(
                primary,
                &candidates,
                &healthy_candidates,
                map,
                store,
                &key,
                cap,
            );
            Ok(take_lease(
                map,
                Some(&mut *live),
                store,
                chosen.clone(),
                Some(&key),
            ))
        }
        Some(entry) => {
            let primary_opt = candidates.iter().copied().find(|a| a.name == entry.account);
            let low_quota_migration = primary_opt
                .is_some_and(|a| !is_healthy_quota(&a.name, quota_scores, tuning.low_quota_pct))
                && !healthy_candidates.is_empty();

            let primary = match primary_opt {
                Some(p) if !low_quota_migration => p,
                _ => {
                    // Permanent migration: primary is cooling/excluded/disabled/removed or low-quota.
                    let replacement = pick_rendezvous(healthy_pool, &key).unwrap_or(candidates[0]);
                    fresh.affinity.insert(
                        key.clone(),
                        AffinityEntry {
                            account: replacement.name.clone(),
                            last_used_at: now,
                        },
                    );
                    store.save(STATE_FILE, &fresh)?;
                    let chosen = spillover_if_overloaded(
                        replacement,
                        &candidates,
                        &healthy_candidates,
                        map,
                        store,
                        &key,
                        cap,
                    );
                    return Ok(take_lease(
                        map,
                        Some(&mut *live),
                        store,
                        chosen.clone(),
                        Some(&key),
                    ));
                }
            };
            let chosen = spillover_if_overloaded(
                primary,
                &candidates,
                &healthy_candidates,
                map,
                store,
                &key,
                cap,
            );
            if chosen.name != primary.name {
                // Temporary overload spillover: keep `state.affinity[key]` intact.
                return Ok(take_lease(
                    map,
                    Some(&mut *live),
                    store,
                    chosen.clone(),
                    Some(&key),
                ));
            }

            if now > entry.last_used_at || gc_changed {
                if let Some(bound) = fresh.affinity.get_mut(&key) {
                    bound.last_used_at = bound.last_used_at.max(now);
                }
                store.save(STATE_FILE, &fresh)?;
            }
            Ok(take_lease(
                map,
                Some(&mut *live),
                store,
                primary.clone(),
                Some(&key),
            ))
        }
    }
}

/// Highest weighted-rendezvous score in `pool`; ties go to the lower priority number, then name.
fn pick_weighted<'a>(
    pool: &[&'a Account],
    affinity_key: &str,
    weights: &BTreeMap<String, f64>,
) -> Option<&'a Account> {
    let score = |a: &Account| {
        let weight = weights.get(&a.name).copied().unwrap_or(1.0);
        weighted_rendezvous_score(affinity_key, &a.name, weight)
    };
    pool.iter().copied().max_by(|a, b| {
        score(*a)
            .total_cmp(&score(*b))
            .then_with(|| b.priority.cmp(&a.priority))
            .then_with(|| b.name.cmp(&a.name))
    })
}

/// Members of `pool` other than `primary` whose in-flight load is below their own capacity.
fn below_cap<'a>(
    pool: &[&'a Account],
    primary: &Account,
    map: &InFlight,
    store: &AccountStore,
    cap_of: &dyn Fn(&Account) -> usize,
) -> Vec<&'a Account> {
    pool.iter()
        .copied()
        .filter(|a| a.name != primary.name && flight_count(map, store, &a.name) < cap_of(*a))
        .collect()
}

/// Weighted `cache_robin` placement. Runs under the same locks as the legacy path (the caller
/// holds `IN_FLIGHT`, `AFFINITY_LIVE` and the store lock) and after parent inheritance and GC.
#[allow(clippy::too_many_arguments)]
fn select_weighted(
    store: &AccountStore,
    candidates: &[&Account],
    fresh: &mut State,
    key: &str,
    now: u64,
    tuning: CacheRobinTuning,
    capacity: f64,
    quota_scores: &BTreeMap<String, f64>,
    quota_windows: &BTreeMap<String, QuotaWindows>,
    gc_changed: bool,
    map: &mut InFlight,
    live: &mut AffinityLiveMap,
) -> anyhow::Result<Selection> {
    let weights: BTreeMap<String, f64> = candidates
        .iter()
        .map(|a| {
            let breakdown = account_weight_with_capacity(
                a.priority,
                quota_windows.get(&a.name),
                now,
                &tuning,
                capacity,
            );
            (a.name.clone(), breakdown.weight)
        })
        .collect();
    let total_weight: f64 = weights.values().sum();
    let view = build_pool_view(candidates, quota_scores, &tuning);
    let total_in_flight: usize = candidates
        .iter()
        .map(|a| flight_count(map, store, &a.name))
        .sum();
    let cap_of = |a: &Account| {
        let weight = weights.get(&a.name).copied().unwrap_or(1.0);
        weighted_cap(total_in_flight, weight, total_weight, &tuning)
    };

    let existing = fresh.affinity.get(key).cloned();
    // `rebind` marks a permanent (re)binding; plain overload spillover never rewrites affinity.
    let (primary, rebind): (&Account, bool) = {
        let replacement = pick_weighted(&view.active_pool, key, &weights).unwrap_or(candidates[0]);
        match &existing {
            None => (replacement, true),
            Some(entry) => match candidates.iter().copied().find(|a| a.name == entry.account) {
                None => (replacement, true),
                Some(bound) => {
                    let unhealthy = !view.healthy.iter().any(|a| a.name == bound.name);
                    let low_quota_migration = unhealthy && !view.healthy.is_empty();
                    let reserve_release =
                        is_reserve(bound.priority, &tuning) && !view.healthy_nonreserve.is_empty();
                    if low_quota_migration || reserve_release {
                        (replacement, true)
                    } else {
                        (bound, false)
                    }
                }
            },
        }
    };
    if rebind {
        fresh.affinity.insert(
            key.to_string(),
            AffinityEntry {
                account: primary.name.clone(),
                last_used_at: now,
            },
        );
        store.save(STATE_FILE, &*fresh)?;
    }

    let chosen: &Account = if flight_count(map, store, &primary.name) < cap_of(primary) {
        primary
    } else {
        let in_pool = below_cap(&view.active_pool, primary, map, store, &cap_of);
        match pick_weighted(&in_pool, key, &weights) {
            Some(best) => best,
            None => {
                let in_fallback = below_cap(&view.spill_fallback, primary, map, store, &cap_of);
                pick_weighted(&in_fallback, key, &weights).unwrap_or(primary)
            }
        }
    };

    if !rebind
        && chosen.name == primary.name
        && let Some(entry) = &existing
        && (now > entry.last_used_at || gc_changed)
    {
        if let Some(bound) = fresh.affinity.get_mut(key) {
            bound.last_used_at = bound.last_used_at.max(now);
        }
        store.save(STATE_FILE, &*fresh)?;
    }
    Ok(take_lease(
        map,
        Some(live),
        store,
        chosen.clone(),
        Some(key),
    ))
}

/// Records that `account` is now in use by this process.
fn take_lease(
    map: &mut InFlight,
    live: Option<&mut AffinityLiveMap>,
    store: &AccountStore,
    account: Account,
    affinity_key: Option<&str>,
) -> Selection {
    let key = flight_key(store, &account.name);
    *map.entry(key.clone()).or_insert(0) += 1;
    let affinity_entry = match (live, affinity_key) {
        (Some(live_map), Some(akey)) => {
            let full = (store.root().to_path_buf(), akey.to_string());
            *live_map.entry(full.clone()).or_insert(0) += 1;
            Some(full)
        }
        _ => None,
    };
    Selection {
        account: Some(account),
        lease: Some(AccountLease {
            key,
            affinity_key: affinity_entry,
        }),
    }
}

/// Whether `session_id` is bound to an account (a resume then keeps that account).
pub fn session_is_bound(store: &AccountStore, session_id: &str) -> bool {
    store.load::<State>(STATE_FILE).is_ok_and(|state| {
        state
            .sessions
            .iter()
            .any(|(id, _)| id.as_str() == session_id)
    })
}

/// Name of the account `session_id` is bound to, if any.
pub fn bound_account(store: &AccountStore, session_id: &str) -> Option<String> {
    let state = store.load::<State>(STATE_FILE).ok()?;
    state
        .sessions
        .iter()
        .find(|(id, _)| id.as_str() == session_id)
        .map(|(_, name)| name.clone())
}

/// Binds a session to an account so that resuming it uses the same account.
pub fn bind_session(store: &AccountStore, session_id: &str, account: &str) -> anyhow::Result<()> {
    let _guard = store.lock()?;
    let mut state: State = store.load(STATE_FILE)?;
    state.sessions.retain(|(id, _)| id.as_str() != session_id);
    state
        .sessions
        .push((session_id.to_string(), account.to_string()));
    let excess = state.sessions.len().saturating_sub(MAX_SESSIONS);
    state.sessions.drain(..excess);
    store.save(STATE_FILE, &state)
}
