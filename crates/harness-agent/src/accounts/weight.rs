//! Weighted `cache_robin` routing: per-account weights, weighted rendezvous hashing and the
//! "why this share" explanation shown by `account usage`.
//!
//! Everything here is pure math over the registry, `state.json` and the cached `quota.json`
//! snapshot: no network, no credentials, no mutation.
//!
//! # Weight
//!
//! ```text
//! weight = priority_factor * quota_factor * urgency_boost
//!
//! priority_factor = 100 / max(priority, 1)
//! quota_factor    = max((min(known(q5h, q7d)) / 100) * capacity_factor, QUOTA_FACTOR_FLOOR)
//!                   (unknown => max(capacity_factor, QUOTA_FACTOR_FLOOR))
//! urgency_boost   = 1 + alpha * clamp(ratio - 1, 0, 2)
//!   hours         = (reset_7d_at - now) / 3600
//!   required_burn = q7d / max(hours, 1.0)                  (percent of quota per hour)
//!   ratio         = required_burn / reference_burn         (reference = 100% / reference hours)
//! ```
//!
//! `capacity_factor` comes from the S11 family registry (`QuotaGroupSpec` / `AccountFamilySpec`).
//! The urgency boost uses the *excess* over an even weekly pace: an account that is on or behind
//! pace is neutral (`1.0`), so remaining capacity is not counted twice (`quota_factor` already
//! rewards it). The maximum boost is `1 + 2 * alpha`.
//!
//! # Placement
//!
//! * Weighted rendezvous: `h = rendezvous_score(key, name)`, `u = ((h >> 11) + 0.5) / 2^53`,
//!   `score = -weight / ln(u)`; the highest score wins and `P(win) = w_i / sum(w)`.
//! * Capacity: `cap = max(min_cap, ceil(f * (L + 1) * w_i / sum(w)), 1)` where `L` is the total
//!   in-flight load. With equal weights this is the classic `f * (L + 1) / n`.
//! * Reserves: accounts whose priority is `>= reserve_priority` only receive new bindings when no
//!   healthy non-reserve account exists.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::router::{
    CacheRobinTuning, active_cooldown_for_model, is_account_usable_for_model, is_healthy_quota,
    rendezvous_score, usable_candidates,
};
use super::usage::{
    QuotaWindows, cached_quota_windows_for_model, exhausted_accounts, fresh_quota_scores_for_model,
    fresh_quota_windows_for_model,
};
use super::{Account, AccountBackend, AccountStore, STATE_FILE, State};

/// Smallest quota factor; keeps a nearly empty account selectable as a last resort.
pub const QUOTA_FACTOR_FLOOR: f64 = 0.02;

/// Persisted tunables (`settings.json` `cache_robin` object). Integers only because
/// `HarnessSettings` derives `Eq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheRobinSettings {
    /// `false` = exact legacy cache_robin (round-robin cold allocation, unweighted rendezvous,
    /// no reserves).
    pub weighted: bool,
    /// Urgency strength in percent (`50` => alpha `0.5`); clamped to `0..=400` when converted.
    pub urgency_alpha_pct: u32,
    /// Hours of the reference burn rate (`168` => even weekly pace); at least `1`.
    pub urgency_reference_hours: u32,
    /// Accounts with `priority >=` this value are reserves.
    pub reserve_priority: i32,
    /// Minimum 5h and 7d remaining quota percentage required for automatic parent-account
    /// inheritance (`25` => both windows >= 25%); clamped to `0..=100` when converted.
    pub parent_affinity_min_quota_pct: u32,
}

impl Default for CacheRobinSettings {
    fn default() -> Self {
        Self {
            weighted: true,
            urgency_alpha_pct: 50,
            urgency_reference_hours: 168,
            reserve_priority: 9999,
            parent_affinity_min_quota_pct: 25,
        }
    }
}

impl CacheRobinSettings {
    /// Whether every tunable still has its default value (such settings are not persisted).
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `100 / max(priority, 1)`: priority 100 is neutral, lower numbers weigh more.
pub fn priority_factor(priority: i32) -> f64 {
    100.0 / f64::from(priority.max(1))
}

/// Remaining-quota factor scaled by a family/group `capacity` factor:
/// `max((min(known(q5h, q7d)) / 100) * capacity, QUOTA_FACTOR_FLOOR)`.
/// Unknown quota (or no windows) uses `max(capacity, QUOTA_FACTOR_FLOOR)`.
pub fn quota_factor_with_capacity(windows: Option<&QuotaWindows>, capacity: f64) -> f64 {
    let cap = if capacity.is_finite() && capacity > 0.0 {
        capacity
    } else {
        1.0
    };
    let frac = match windows {
        Some(w) => [w.q5h, w.q7d]
            .into_iter()
            .flatten()
            .filter(|v| v.is_finite())
            .reduce(f64::min)
            .map_or(1.0, |min| min / 100.0),
        None => 1.0,
    };
    (frac * cap).max(QUOTA_FACTOR_FLOOR)
}

/// Remaining-quota factor: the smaller known window / 100, at least [`QUOTA_FACTOR_FLOOR`].
/// Unknown quota (or no windows) is neutral `1.0`.
pub fn quota_factor(windows: Option<&QuotaWindows>) -> f64 {
    quota_factor_with_capacity(windows, 1.0)
}

/// Boost for accounts whose 7d quota must burn faster than an even pace to be used before its
/// reset. Neutral `1.0` without a 7d reading, a future reset, or with alpha `0`.
pub fn urgency_boost(windows: Option<&QuotaWindows>, now: u64, tuning: &CacheRobinTuning) -> f64 {
    let alpha = tuning.urgency_alpha;
    let reference = tuning.reference_burn_pct_per_hour;
    if !alpha.is_finite() || alpha <= 0.0 || !reference.is_finite() || reference <= 0.0 {
        return 1.0;
    }
    let Some(windows) = windows else {
        return 1.0;
    };
    let (Some(q7d), Some(reset)) = (windows.q7d, windows.reset_7d_at) else {
        return 1.0;
    };
    if !q7d.is_finite() || reset <= now {
        return 1.0;
    }
    let hours = (reset - now) as f64 / 3600.0;
    let required_burn = q7d / hours.max(1.0);
    let ratio = required_burn / reference;
    if !ratio.is_finite() {
        return 1.0;
    }
    1.0 + alpha * (ratio - 1.0).clamp(0.0, 2.0)
}

/// The three factors of an account weight and their product.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WeightBreakdown {
    pub priority_factor: f64,
    pub quota_factor: f64,
    pub urgency_boost: f64,
    pub weight: f64,
}

impl WeightBreakdown {
    const NEUTRAL: Self = Self {
        priority_factor: 1.0,
        quota_factor: 1.0,
        urgency_boost: 1.0,
        weight: 1.0,
    };
}

/// Routing weight of one account scaled by a family/group `capacity` factor; always finite and
/// `> 0`. All factors are `1.0` when `tuning.weighted` is off.
pub fn account_weight_with_capacity(
    priority: i32,
    windows: Option<&QuotaWindows>,
    now: u64,
    tuning: &CacheRobinTuning,
    capacity: f64,
) -> WeightBreakdown {
    if !tuning.weighted {
        return WeightBreakdown::NEUTRAL;
    }
    let priority_factor = priority_factor(priority);
    let quota_factor = quota_factor_with_capacity(windows, capacity);
    let urgency_boost = urgency_boost(windows, now, tuning);
    let product = priority_factor * quota_factor * urgency_boost;
    let weight = if product.is_finite() && product > 0.0 {
        product
    } else {
        1.0
    };
    WeightBreakdown {
        priority_factor,
        quota_factor,
        urgency_boost,
        weight,
    }
}

/// Routing weight of one account; always finite and `> 0`. All factors are `1.0` when
/// `tuning.weighted` is off.
pub fn account_weight(
    priority: i32,
    windows: Option<&QuotaWindows>,
    now: u64,
    tuning: &CacheRobinTuning,
) -> WeightBreakdown {
    account_weight_with_capacity(priority, windows, now, tuning, 1.0)
}

/// Reserve accounts only take new bindings when no healthy non-reserve account exists.
pub fn is_reserve(priority: i32, tuning: &CacheRobinTuning) -> bool {
    tuning.weighted && priority >= tuning.reserve_priority
}

/// Per-account in-flight capacity: `max(min_cap, ceil(f * (L + 1) * weight / total_weight), 1)`.
pub fn weighted_cap(
    total_in_flight: usize,
    weight: f64,
    total_weight: f64,
    tuning: &CacheRobinTuning,
) -> usize {
    let factor = if tuning.overload_factor.is_finite() && tuning.overload_factor > 0.0 {
        tuning.overload_factor
    } else {
        1.25
    };
    let l = total_in_flight as f64;
    let scaled = if total_weight.is_finite() && total_weight > 0.0 && weight.is_finite() {
        (factor * (l + 1.0) * weight / total_weight).ceil()
    } else {
        (factor * (l + 1.0)).ceil()
    };
    let scaled_usize = if scaled.is_finite() && scaled > 0.0 {
        scaled as usize
    } else {
        1
    };
    tuning.min_cap.max(scaled_usize).max(1)
}

/// Weighted rendezvous score; the highest score wins and `P(win) = weight / sum(weights)`.
pub fn weighted_rendezvous_score(affinity_key: &str, account_name: &str, weight: f64) -> f64 {
    let hash = rendezvous_score(affinity_key, account_name);
    // Uniform in the open interval (0, 1).
    let u = ((hash >> 11) as f64 + 0.5) / 9_007_199_254_740_992.0;
    let weight = if weight.is_finite() && weight > 0.0 {
        weight
    } else {
        f64::MIN_POSITIVE
    };
    -weight / u.ln()
}

/// Account pools derived from the eligible candidates; shared by the router and
/// [`explain_cache_robin`] so they cannot drift.
pub(super) struct PoolView<'a> {
    /// Candidates whose combined quota is not low (unknown counts as healthy).
    pub(super) healthy: Vec<&'a Account>,
    /// `healthy` minus reserves.
    pub(super) healthy_nonreserve: Vec<&'a Account>,
    /// Where new bindings go: healthy non-reserves, else healthy, else all candidates.
    pub(super) active_pool: Vec<&'a Account>,
    /// Temporary spillover fallback: candidates minus reserves when a healthy non-reserve exists.
    pub(super) spill_fallback: Vec<&'a Account>,
}

pub(super) fn build_pool_view<'a>(
    candidates: &[&'a Account],
    quota_scores: &BTreeMap<String, f64>,
    tuning: &CacheRobinTuning,
) -> PoolView<'a> {
    let healthy: Vec<&'a Account> = candidates
        .iter()
        .copied()
        .filter(|a| is_healthy_quota(&a.name, quota_scores, tuning.low_quota_pct))
        .collect();
    let healthy_nonreserve: Vec<&'a Account> = healthy
        .iter()
        .copied()
        .filter(|a| !is_reserve(a.priority, tuning))
        .collect();
    let active_pool: Vec<&'a Account> = if !healthy_nonreserve.is_empty() {
        healthy_nonreserve.clone()
    } else if !healthy.is_empty() {
        healthy.clone()
    } else {
        candidates.to_vec()
    };
    let spill_fallback: Vec<&'a Account> = if healthy_nonreserve.is_empty() {
        candidates.to_vec()
    } else {
        candidates
            .iter()
            .copied()
            .filter(|a| !is_reserve(a.priority, tuning))
            .collect()
    };
    PoolView {
        healthy,
        healthy_nonreserve,
        active_pool,
        spill_fallback,
    }
}

/// One line of the routing explanation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountWeightRow {
    pub name: String,
    pub priority: i32,
    /// Enabled, not cooling and not exhausted while others are healthy (a routing candidate).
    pub eligible: bool,
    pub healthy: bool,
    pub reserve: bool,
    /// Member of the pool that receives new bindings.
    pub in_pool: bool,
    pub q5h: Option<f64>,
    pub q7d: Option<f64>,
    pub hours_to_7d_reset: Option<f64>,
    pub breakdown: WeightBreakdown,
    /// `weight / sum(weight over in-pool rows) * 100`; `0.0` when not in the pool.
    pub share_pct: f64,
    /// Short reason, e.g. `pool`, `reserve (idle)`, `cooling`, `low quota`.
    pub note: String,
}

/// Explains how `family` accounts share new bindings under weighted `cache_robin`.
///
/// Reads only the registry, `state.json` and the cached `quota.json` (no network, no
/// credentials). Rows are sorted by `(priority, name)`. When no account is eligible every row has
/// `in_pool == false`; that is not an error.
pub fn explain_cache_robin(
    store: &AccountStore,
    family: AccountBackend,
    model_hint: Option<&str>,
    now: u64,
    tuning: CacheRobinTuning,
) -> anyhow::Result<Vec<AccountWeightRow>> {
    let accounts = store.list()?;
    let state: State = store.load(STATE_FILE)?;
    let exhausted = exhausted_accounts(store, now, model_hint);
    let quota_scores = fresh_quota_scores_for_model(store, now, model_hint);
    let windows = fresh_quota_windows_for_model(store, now, model_hint);

    let mut family_accounts: Vec<&Account> =
        accounts.iter().filter(|a| a.backend == family).collect();
    family_accounts.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
    let candidates: Vec<&Account> = usable_candidates(
        family,
        &family_accounts,
        &state,
        now,
        &[],
        &exhausted,
        model_hint,
    )
    .unwrap_or_default();
    let view = build_pool_view(&candidates, &quota_scores, &tuning);
    let capacity = super::quota_capacity_factor(family, model_hint);

    let mut rows: Vec<AccountWeightRow> = family_accounts
        .iter()
        .map(|account| {
            let name = account.name.as_str();
            let is_in = |list: &Vec<&Account>| list.iter().any(|a| a.name == name);
            let eligible = is_in(&candidates);
            let healthy = eligible && is_in(&view.healthy);
            let in_pool = eligible && is_in(&view.active_pool);
            let reserve = is_reserve(account.priority, &tuning);
            let account_windows = windows.get(name);
            let breakdown = account_weight_with_capacity(
                account.priority,
                account_windows,
                now,
                &tuning,
                capacity,
            );
            let hours_to_7d_reset = account_windows
                .and_then(|w| w.reset_7d_at)
                .filter(|&reset| reset > now)
                .map(|reset| (reset - now) as f64 / 3600.0);
            let cooling = active_cooldown_for_model(account, &state, now, model_hint).is_some();
            let note = if !account.enabled {
                "disabled".to_string()
            } else if cooling {
                "cooling".to_string()
            } else if !eligible {
                if exhausted.contains(name) {
                    "exhausted".to_string()
                } else {
                    "unavailable".to_string()
                }
            } else if !healthy && !in_pool {
                "low quota".to_string()
            } else if !healthy {
                "low quota (fallback)".to_string()
            } else if reserve && !in_pool {
                "reserve (idle)".to_string()
            } else if reserve {
                "reserve (active: no other healthy account)".to_string()
            } else if breakdown.urgency_boost > 1.0 + 1e-9 {
                format!("7d resets soon: boost x{:.2}", breakdown.urgency_boost)
            } else if account_windows.is_none() {
                "quota unknown (neutral)".to_string()
            } else {
                "pool".to_string()
            };
            AccountWeightRow {
                name: account.name.clone(),
                priority: account.priority,
                eligible,
                healthy,
                reserve,
                in_pool,
                q5h: account_windows.and_then(|w| w.q5h),
                q7d: account_windows.and_then(|w| w.q7d),
                hours_to_7d_reset,
                breakdown,
                share_pct: 0.0,
                note,
            }
        })
        .collect();

    let pool_total: f64 = rows
        .iter()
        .filter(|r| r.in_pool)
        .map(|r| r.breakdown.weight)
        .sum();
    if pool_total.is_finite() && pool_total > 0.0 {
        for row in rows.iter_mut().filter(|r| r.in_pool) {
            row.share_pct = row.breakdown.weight / pool_total * 100.0;
        }
    }
    Ok(rows)
}

fn fmt_pct(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_string(), |v| format!("{v:.0}%"))
}

fn fmt_reset(hours: Option<f64>) -> String {
    let Some(hours) = hours else {
        return "-".to_string();
    };
    if hours < 1.0 {
        return "<1h".to_string();
    }
    let total = hours.round() as u64;
    if total < 24 {
        format!("{total}h")
    } else {
        format!("{}d {}h", total / 24, total % 24)
    }
}

/// Compact aligned text table of `rows` for `account usage`.
pub fn format_cache_robin_weights(
    family: AccountBackend,
    rows: &[AccountWeightRow],
    tuning: &CacheRobinTuning,
) -> String {
    format_cache_robin_weights_titled(family.label(), rows, tuning)
}

/// Compact aligned text table of `rows` with an explicit group title (e.g. `"agy / gemini"` or
/// `"agy / claude/gpt"`).
pub fn format_cache_robin_weights_titled(
    title: &str,
    rows: &[AccountWeightRow],
    tuning: &CacheRobinTuning,
) -> String {
    let mut out = format!("Routing weights (cache_robin, {title}):\n");
    if !tuning.weighted {
        out.push_str("  weighting off: legacy round-robin\n");
    }
    let name_w = rows
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(0)
        .max(4);
    out.push_str(&format!(
        "  {:<name_w$}  {:>5}  {:>4}  {:>4}  {:>8}  {:>6}  {:>6}  {:>8}  {:>7}  {:>6}  note\n",
        "name", "prio", "5h", "7d", "7d reset", "prio×", "quota×", "urgency×", "weight", "share",
    ));
    for row in rows {
        let share = if row.in_pool {
            format!("{:.1}%", row.share_pct)
        } else {
            "-".to_string()
        };
        out.push_str(&format!(
            "  {:<name_w$}  {:>5}  {:>4}  {:>4}  {:>8}  {:>6.2}  {:>6.2}  {:>8.2}  {:>7.3}  {:>6}  {}\n",
            row.name,
            row.priority,
            fmt_pct(row.q5h),
            fmt_pct(row.q7d),
            fmt_reset(row.hours_to_7d_reset),
            row.breakdown.priority_factor,
            row.breakdown.quota_factor,
            row.breakdown.urgency_boost,
            row.breakdown.weight,
            share,
            row.note,
        ));
    }
    let reference_hours = if tuning.reference_burn_pct_per_hour.is_finite()
        && tuning.reference_burn_pct_per_hour > 0.0
    {
        100.0 / tuning.reference_burn_pct_per_hour
    } else {
        0.0
    };
    out.push_str(&format!(
        "  alpha {:.2}, reference {:.0}h, reserve priority >= {}\n",
        tuning.urgency_alpha, reference_hours, tuning.reserve_priority
    ));
    out
}

/// Priority / availability tier of a role candidate's backing `(backend, quota_bucket)`.
///
/// Ordered strictly from most preferred (`Primary`) to least preferred (`Missing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateTier {
    /// Backed by at least one healthy, non-reserve, non-cooling, non-exhausted account.
    Primary,
    /// Backed only by healthy reserve account(s) (`priority >= reserve_priority`).
    Reserve,
    /// Backend is available without registered accounts (e.g. `opencode` or default host login).
    Default,
    /// Usable non-exhausted account exists, but all usable accounts are below `low_quota_pct`.
    Low,
    /// All backing accounts are cooling down, exhausted, or disabled.
    Unavailable,
    /// Backend binary is not installed.
    Missing,
}

impl CandidateTier {
    /// Strict ordering key (lower is better).
    pub const fn rank_order(self) -> u8 {
        match self {
            Self::Primary => 0,
            Self::Reserve => 1,
            Self::Default => 2,
            Self::Low => 3,
            Self::Unavailable => 4,
            Self::Missing => 5,
        }
    }

    /// Short human-readable tier label for CLI, Telegram, API, and Web UI outputs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Reserve => "reserve",
            Self::Default => "default",
            Self::Low => "low",
            Self::Unavailable => "unavailable",
            Self::Missing => "missing",
        }
    }

    /// Whether the candidate has at least one usable (non-exhausted, non-cooling, installed) path.
    pub const fn is_usable(self) -> bool {
        matches!(
            self,
            Self::Primary | Self::Reserve | Self::Default | Self::Low
        )
    }
}

/// Pure, read-only dynamic ranking evaluation for one `(backend, quota_bucket, account)` candidate.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CandidateQuotaEval {
    pub tier: CandidateTier,
    /// Lowest numeric account priority among the winning tier's accounts, if account-backed.
    pub priority: Option<i32>,
    /// Computed `cache_robin` effective weight of the best available account in the winning tier
    /// (`0.0` when unavailable/missing; `1.0` for untracked default login).
    pub score: f64,
    /// Quota bucket label (e.g. `"agy/gemini"`, `"agy/claude/gpt"`, `"claude"`, `"chatgpt"`, `"opencode"`).
    pub quota_bucket: String,
    /// Best backing account name in the winning tier, if any.
    pub best_account: Option<String>,
    /// Cached 5h remaining quota percentage of `best_account` for `quota_bucket`, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_q5h: Option<f64>,
    /// Cached 7d remaining quota percentage of `best_account` for `quota_bucket`, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_q7d: Option<f64>,
    /// Optional human-readable status detail (e.g. cooldown/exhaustion reason).
    pub reason: Option<String>,
}

/// Canonical quota bucket label for `(family, model_hint)`.
pub fn quota_bucket_label(family: AccountBackend, model_hint: Option<&str>) -> String {
    let fam = super::family_for(family);
    match fam.quota_group_for_model(model_hint) {
        Some(group) => format!("{}/{group}", fam.spec().id),
        None => fam.spec().id.to_string(),
    }
}

/// Evaluates a candidate's dynamic ranking tier and `cache_robin` quota score against `store`.
///
/// Delegates to [`evaluate_account_candidate_in_store_excluding`] with an empty exclusion list.
pub fn evaluate_account_candidate_in_store(
    store: Option<&AccountStore>,
    family: AccountBackend,
    model_hint: Option<&str>,
    pinned_account: Option<&str>,
    now: u64,
    tuning: &CacheRobinTuning,
) -> CandidateQuotaEval {
    evaluate_account_candidate_in_store_excluding(
        store,
        family,
        model_hint,
        pinned_account,
        &[],
        now,
        tuning,
    )
}

/// Evaluates a candidate's dynamic ranking tier and `cache_robin` quota score against `store`,
/// skipping any account listed in `exclude_accounts`.
///
/// Pure calculation over the registry, `state.json`, and cached `quota.json` (no network or mutation):
/// - Healthy non-reserve accounts form `CandidateTier::Primary`, ordered strictly by lowest numeric
///   `priority`, then highest `account_weight_with_capacity(...).weight` within that priority tier.
/// - Healthy reserve accounts (`priority >= reserve_priority`) form `CandidateTier::Reserve`.
/// - Usable accounts below `low_quota_pct` form `CandidateTier::Low`.
/// - Exhausted / cooling / disabled buckets form `CandidateTier::Unavailable`.
/// - Families with zero registered accounts (when unpinned) return `CandidateTier::Default` (score `1.0`).
pub fn evaluate_account_candidate_in_store_excluding(
    store: Option<&AccountStore>,
    family: AccountBackend,
    model_hint: Option<&str>,
    pinned_account: Option<&str>,
    exclude_accounts: &[String],
    now: u64,
    tuning: &CacheRobinTuning,
) -> CandidateQuotaEval {
    let quota_bucket = quota_bucket_label(family, model_hint);
    let label = match pinned_account {
        Some(name) => format!("{}@{name}", family.label()),
        None => family.label().to_string(),
    };
    let model_suffix = model_hint
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| format!(" for `{m}`"))
        .unwrap_or_default();

    let Some(store) = store else {
        return CandidateQuotaEval {
            tier: CandidateTier::Default,
            priority: None,
            score: 1.0,
            quota_bucket,
            best_account: None,
            best_q5h: None,
            best_q7d: None,
            reason: None,
        };
    };
    let Ok(accounts) = store.list() else {
        return CandidateQuotaEval {
            tier: CandidateTier::Default,
            priority: None,
            score: 1.0,
            quota_bucket,
            best_account: None,
            best_q5h: None,
            best_q7d: None,
            reason: None,
        };
    };
    let Ok(state) = store.load::<State>(STATE_FILE) else {
        return CandidateQuotaEval {
            tier: CandidateTier::Default,
            priority: None,
            score: 1.0,
            quota_bucket,
            best_account: None,
            best_q5h: None,
            best_q7d: None,
            reason: None,
        };
    };

    let family_accounts: Vec<&Account> = match pinned_account {
        Some(pin) => accounts
            .iter()
            .filter(|a| a.backend == family && a.name == pin)
            .collect(),
        None => accounts.iter().filter(|a| a.backend == family).collect(),
    };

    if family_accounts.is_empty() {
        return match pinned_account {
            Some(_) => CandidateQuotaEval {
                tier: CandidateTier::Unavailable,
                priority: None,
                score: 0.0,
                quota_bucket,
                best_account: None,
                best_q5h: None,
                best_q7d: None,
                reason: Some(format!("{label}: disabled")),
            },
            None => CandidateQuotaEval {
                tier: CandidateTier::Default,
                priority: None,
                score: 1.0,
                quota_bucket,
                best_account: None,
                best_q5h: None,
                best_q7d: None,
                reason: None,
            },
        };
    }

    let exhausted = exhausted_accounts(store, now, model_hint);
    let quota_scores = fresh_quota_scores_for_model(store, now, model_hint);
    let windows = cached_quota_windows_for_model(store, now, model_hint);
    let capacity = super::quota_capacity_factor(family, model_hint);

    let active_not_cooling: Vec<&Account> = family_accounts
        .iter()
        .copied()
        .filter(|a| is_account_usable_for_model(a, &state, now, exclude_accounts, model_hint))
        .collect();
    let usable: Vec<&Account> = active_not_cooling
        .iter()
        .copied()
        .filter(|a| !exhausted.contains(&a.name))
        .collect();

    if usable.is_empty() {
        let excluded_any = family_accounts
            .iter()
            .any(|a| a.enabled && exclude_accounts.contains(&a.name));
        let reason = if !active_not_cooling.is_empty() {
            format!("{label}: quota exhausted{model_suffix}")
        } else if let Some(reset) = family_accounts
            .iter()
            .filter(|a| a.enabled)
            .filter_map(|a| active_cooldown_for_model(a, &state, now, model_hint))
            .min()
        {
            let reset_in_secs = reset.saturating_sub(now);
            format!("{label}: cooling down{model_suffix} (reset in {reset_in_secs}s)")
        } else if excluded_any {
            format!("{label}: quota exhausted{model_suffix}")
        } else {
            format!("{label}: disabled")
        };
        return CandidateQuotaEval {
            tier: CandidateTier::Unavailable,
            priority: None,
            score: 0.0,
            quota_bucket,
            best_account: None,
            best_q5h: None,
            best_q7d: None,
            reason: Some(reason),
        };
    }

    let pick_best_in_group = |group: &[&Account]| -> (i32, f64, String) {
        let best_priority = group
            .iter()
            .map(|a| a.priority)
            .min()
            .expect("non-empty group");
        let mut best: Option<(f64, &str)> = None;
        for acct in group
            .iter()
            .copied()
            .filter(|a| a.priority == best_priority)
        {
            let w = account_weight_with_capacity(
                acct.priority,
                windows.get(&acct.name),
                now,
                tuning,
                capacity,
            )
            .weight;
            match best {
                None => best = Some((w, acct.name.as_str())),
                Some((bw, bn)) => {
                    if w > bw + 1e-9 || ((w - bw).abs() <= 1e-9 && acct.name.as_str() < bn) {
                        best = Some((w, acct.name.as_str()));
                    }
                }
            }
        }
        let (score, name) = best.expect("at least one account with best_priority");
        (best_priority, score, name.to_string())
    };

    let healthy_nonreserve: Vec<&Account> = usable
        .iter()
        .copied()
        .filter(|a| {
            is_healthy_quota(&a.name, &quota_scores, tuning.low_quota_pct)
                && !is_reserve(a.priority, tuning)
        })
        .collect();
    if !healthy_nonreserve.is_empty() {
        let (priority, score, best_account) = pick_best_in_group(&healthy_nonreserve);
        let best_windows = windows.get(&best_account);
        let best_q5h = best_windows.and_then(|w| w.q5h);
        let best_q7d = best_windows.and_then(|w| w.q7d);
        return CandidateQuotaEval {
            tier: CandidateTier::Primary,
            priority: Some(priority),
            score,
            quota_bucket,
            best_account: Some(best_account),
            best_q5h,
            best_q7d,
            reason: None,
        };
    }

    let healthy_reserve: Vec<&Account> = usable
        .iter()
        .copied()
        .filter(|a| {
            is_healthy_quota(&a.name, &quota_scores, tuning.low_quota_pct)
                && is_reserve(a.priority, tuning)
        })
        .collect();
    if !healthy_reserve.is_empty() {
        let (priority, score, best_account) = pick_best_in_group(&healthy_reserve);
        let best_windows = windows.get(&best_account);
        let best_q5h = best_windows.and_then(|w| w.q5h);
        let best_q7d = best_windows.and_then(|w| w.q7d);
        return CandidateQuotaEval {
            tier: CandidateTier::Reserve,
            priority: Some(priority),
            score,
            quota_bucket,
            best_account: Some(best_account),
            best_q5h,
            best_q7d,
            reason: None,
        };
    }

    let (priority, score, best_account) = pick_best_in_group(&usable);
    let best_windows = windows.get(&best_account);
    let best_q5h = best_windows.and_then(|w| w.q5h);
    let best_q7d = best_windows.and_then(|w| w.q7d);
    CandidateQuotaEval {
        tier: CandidateTier::Low,
        priority: Some(priority),
        score,
        quota_bucket,
        best_account: Some(best_account),
        best_q5h,
        best_q7d,
        reason: Some(format!("{label}: low quota{model_suffix}")),
    }
}

#[cfg(test)]
mod weight_math_tests {
    use super::*;

    fn tuning() -> CacheRobinTuning {
        CacheRobinTuning::default()
    }

    #[test]
    fn settings_default_is_default() {
        assert!(CacheRobinSettings::default().is_default());
        let changed = CacheRobinSettings {
            weighted: false,
            ..CacheRobinSettings::default()
        };
        assert!(!changed.is_default());
    }

    #[test]
    fn priority_and_quota_factors() {
        assert_eq!(priority_factor(100), 1.0);
        assert_eq!(priority_factor(50), 2.0);
        assert_eq!(priority_factor(0), 100.0);
        assert_eq!(quota_factor(None), 1.0);
        assert_eq!(quota_factor(Some(&QuotaWindows::default())), 1.0);
        let w = QuotaWindows {
            q5h: Some(80.0),
            q7d: Some(40.0),
            reset_7d_at: None,
        };
        assert!((quota_factor(Some(&w)) - 0.4).abs() < 1e-12);
        let empty = QuotaWindows {
            q5h: Some(0.0),
            q7d: None,
            reset_7d_at: None,
        };
        assert_eq!(quota_factor(Some(&empty)), QUOTA_FACTOR_FLOOR);
    }

    #[test]
    fn capacity_factor_scales_quota_factor_and_preserves_floor() {
        let full = QuotaWindows {
            q5h: Some(100.0),
            q7d: Some(100.0),
            reset_7d_at: None,
        };
        let sixty = QuotaWindows {
            q5h: Some(60.0),
            q7d: Some(100.0),
            reset_7d_at: None,
        };
        let empty = QuotaWindows {
            q5h: Some(0.0),
            q7d: Some(100.0),
            reset_7d_at: None,
        };
        assert_eq!(quota_factor_with_capacity(Some(&full), 0.25), 0.25);
        assert_eq!(quota_factor_with_capacity(Some(&full), 1.0), 1.0);
        assert!(
            quota_factor_with_capacity(Some(&full), 0.25)
                < quota_factor_with_capacity(Some(&full), 1.0)
        );
        assert_eq!(quota_factor_with_capacity(Some(&sixty), 1.0), 0.60);
        assert!(
            quota_factor_with_capacity(Some(&sixty), 1.0)
                > quota_factor_with_capacity(Some(&full), 0.25)
        );
        assert_eq!(
            quota_factor_with_capacity(Some(&empty), 0.25),
            QUOTA_FACTOR_FLOOR
        );
        assert_eq!(quota_factor_with_capacity(None, 0.25), 0.25);
    }

    #[test]
    fn urgency_is_neutral_without_data_and_capped() {
        let t = tuning();
        assert_eq!(urgency_boost(None, 0, &t), 1.0);
        let no_reset = QuotaWindows {
            q5h: None,
            q7d: Some(80.0),
            reset_7d_at: None,
        };
        assert_eq!(urgency_boost(Some(&no_reset), 0, &t), 1.0);
        let past = QuotaWindows {
            q5h: None,
            q7d: Some(80.0),
            reset_7d_at: Some(10),
        };
        assert_eq!(urgency_boost(Some(&past), 10, &t), 1.0);
        let soon = QuotaWindows {
            q5h: None,
            q7d: Some(80.0),
            reset_7d_at: Some(24 * 3600),
        };
        let boost = urgency_boost(Some(&soon), 0, &t);
        assert!(
            (boost - (1.0 + 2.0 * t.urgency_alpha)).abs() < 1e-9,
            "{boost}"
        );
        let relaxed = QuotaWindows {
            q5h: None,
            q7d: Some(10.0),
            reset_7d_at: Some(168 * 3600),
        };
        assert_eq!(urgency_boost(Some(&relaxed), 0, &t), 1.0);
    }

    #[test]
    fn weighted_off_is_neutral() {
        let t = CacheRobinTuning {
            weighted: false,
            ..tuning()
        };
        let b = account_weight(10, None, 0, &t);
        assert_eq!(b.weight, 1.0);
        assert!(!is_reserve(9999, &t));
    }

    #[test]
    fn cap_with_equal_weights_matches_even_split() {
        let t = tuning();
        // f * (L + 1) / n = 1.25 * 17 / 2 = 10.625 -> 11
        assert_eq!(weighted_cap(16, 1.0, 2.0, &t), 11);
        // min_cap floors small shares.
        assert_eq!(weighted_cap(0, 0.1, 100.0, &t), t.min_cap);
    }

    #[test]
    fn rendezvous_follows_weights() {
        let mut heavy = 0usize;
        let total = 2000usize;
        for i in 0..total {
            let key = format!("claude:default:{i:016x}");
            let a = weighted_rendezvous_score(&key, "alpha", 3.0);
            let b = weighted_rendezvous_score(&key, "beta", 1.0);
            if a > b {
                heavy += 1;
            }
        }
        let share = heavy as f64 / total as f64;
        assert!((0.68..0.82).contains(&share), "{share}");
    }
}
