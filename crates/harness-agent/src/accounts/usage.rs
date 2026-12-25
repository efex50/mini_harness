//! Quota-error detection, cooldowns and per-account token and cost windows.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;
use harness_core::error::{FetchFailure, FetchOutcome, SkipReason};
use harness_core::fleet::redact::redact_secrets;
use harness_core::sync::lock_or_recover;
use serde::{Deserialize, Serialize};

use super::router::is_account_usable;
use super::{
    Account, AccountBackend, AccountStore, DEFAULT_PRIORITY, QUOTA_FILE, STATE_FILE, State,
    USAGE_FILE, default_priority, now_secs,
};
use crate::acp::TokenUsage;

const DEFAULT_COOLDOWN_SECS: u64 = 15 * 60;
const MAX_COOLDOWN_SECS: u64 = 7 * 24 * 3600;
const MAX_FUTURE_TIMESTAMP_SECS: u64 = 30 * 24 * 3600;
const HOUR_SECS: u64 = 3600;
/// Window lengths in hours: 5 hours, 24 hours and 7 days.
const WINDOW_HOURS: [u64; 3] = [5, 24, 168];
const RETAIN_HOURS: u64 = 168;

const QUOTA_MARKERS: &[&str] = &[
    "rate limit",
    "rate_limit",
    "ratelimit",
    "rate-limit",
    "usage limit",
    "hit your limit",
    "too many requests",
    "resource_exhausted",
    "resource exhausted",
    "credit balance is too low",
    "429 too many",
    "third-party quota",
    "quota reached",
];

/// Words after which a standalone 429 is an HTTP status, not a line or file number.
const STATUS_429_PREFIXES: &[&str] = &[
    "status",
    "status code",
    "http",
    "http/1.1",
    "http/2",
    "error",
    "code",
];

/// Token and cost totals for one time window.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageWindow {
    pub turns: u64,
    pub input: u64,
    pub output: u64,
    pub cost_usd: f64,
}

impl UsageWindow {
    fn absorb(&mut self, other: &Self) {
        self.turns += other.turns;
        self.input += other.input;
        self.output += other.output;
        self.cost_usd += other.cost_usd;
    }
}

/// One provider quota bucket, e.g. `Gemini 5h` with the share still available.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaBucket {
    pub label: String,
    pub remaining_pct: Option<f64>,
    pub resets_at: Option<String>,
    pub disabled: bool,
    /// Free-form text for buckets without a percentage, such as a currency balance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Usage of one account over the 5 hour, 24 hour and 7 day windows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountUsage {
    pub name: String,
    pub backend: AccountBackend,
    pub enabled: bool,
    pub tags: BTreeSet<String>,
    pub last_5h: UsageWindow,
    pub day: UsageWindow,
    pub week: UsageWindow,
    pub cooldown_until: Option<u64>,
    /// Output of the provider's own usage command, when it has one.
    pub native: Option<String>,
    /// Structured provider quota buckets; empty when unavailable.
    #[serde(default)]
    pub quotas: Vec<QuotaBucket>,
    /// Display name of the provider when it differs from the account family, e.g. `opencode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_label: Option<String>,
    /// Selection priority of the account (lower is preferred).
    #[serde(default = "default_priority")]
    pub priority: i32,
    /// Why the quota buckets are missing or out of date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_note: Option<String>,
}

/// Quota buckets of one account as last fetched, kept in `quota.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct QuotaSnapshot {
    /// Unix seconds at which the buckets were fetched.
    pub fetched_at: u64,
    pub buckets: Vec<QuotaBucket>,
}

/// Account name to its last quota snapshot.
type QuotaMap = BTreeMap<String, QuotaSnapshot>;

/// Snapshots older than this count as unknown when choosing an account.
pub(super) const QUOTA_MAX_AGE_SECS: u64 = 30 * 60;
/// Upper bound for one whole quota refresh round.
const QUOTA_REFRESH_TIMEOUT: Duration = Duration::from_secs(3);

/// Account name to unix hour to totals.
type UsageMap = BTreeMap<String, BTreeMap<u64, UsageWindow>>;

/// Whether an error message describes a quota or rate limit.
pub fn is_quota_error(detail: &str) -> bool {
    let text = detail.to_ascii_lowercase();
    QUOTA_MARKERS.iter().any(|marker| text.contains(*marker))
        || text.replace("disk quota", "").contains("quota")
        || has_status_429(&text)
}

fn has_status_429(text: &str) -> bool {
    text.match_indices("429").any(|(i, _)| {
        let after = text[i + 3..].chars().next();
        if after.is_some_and(|c| c.is_ascii_alphanumeric()) {
            return false;
        }
        // Skip separators, so `status=429` and `"code": 429` count too.
        let head = text[..i].trim_end_matches([' ', ':', '=', '"']);
        STATUS_429_PREFIXES.iter().any(|prefix| {
            head.strip_suffix(prefix)
                .is_some_and(|rest| !rest.ends_with(|c: char| c.is_ascii_alphanumeric()))
        })
    })
}

/// Longest in-band warning (bytes) that is still treated as a standalone quota notice rather
/// than ordinary prose that happens to mention a quota.
pub const IN_BAND_WARNING_MAX_BYTES: usize = 512;

/// Process exit code of a one-shot run that ended with only an in-band quota warning
/// (`EX_TEMPFAIL`), so orchestrators can tell it apart from success and from hard failures.
pub const QUOTA_EXIT_CODE: i32 = 75;

/// An agent turn that completed "successfully" but whose answer is an in-band quota warning
/// (e.g. `⚠ Individual quota reached. ... Resets in 2h9m7s.`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InBandQuotaError {
    /// Account the turn ran on, when a named account was used.
    pub account: Option<String>,
    /// The warning line as printed by the agent.
    pub warning: String,
}

impl std::fmt::Display for InBandQuotaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.account {
            Some(name) => write!(f, "account `{name}` hit its quota: {}", self.warning),
            None => write!(f, "quota reached: {}", self.warning),
        }
    }
}

impl std::error::Error for InBandQuotaError {}

/// The trailing in-band quota warning of an agent answer, if any.
///
/// The last `⚠` must start a line, and everything from it to the end of the answer must be short
/// ([`IN_BAND_WARNING_MAX_BYTES`]) and look like a quota error. Text before the warning is
/// allowed. Backend-agnostic: callers decide which backends to apply it to.
pub fn in_band_quota_warning_text(answer: &str) -> Option<&str> {
    let idx = answer.rfind('⚠')?;
    let line_start = answer[..idx].rfind('\n').map_or(0, |i| i + 1);
    if !answer[line_start..idx].trim().is_empty() {
        return None;
    }
    let segment = answer[idx..].trim();
    (segment.len() <= IN_BAND_WARNING_MAX_BYTES && is_quota_error(segment)).then_some(segment)
}

/// Remaining-quota percentage below which an account counts as exhausted.
pub(super) const EXHAUSTED_PCT: f64 = 1.0;

/// Parses a bucket's `resets_at` string as either an ISO-8601 timestamp or a relative duration
/// anchored at `fetched_at`.
fn bucket_reset_ts(resets_at: Option<&str>, fetched_at: u64) -> Option<u64> {
    let raw = resets_at?.trim();
    if raw.is_empty() {
        return None;
    }
    iso_at(raw.as_bytes()).or_else(|| parse_reset_time(raw, fetched_at))
}

/// True when any relevant bucket in `buckets` is currently exhausted at `now`.
///
/// A bucket with a parseable `resets_at` timestamp (ISO-8601 or relative to `fetched_at`) stays
/// exhausted until `reset_ts` even if the snapshot itself is older than [`QUOTA_MAX_AGE_SECS`],
/// and stops counting as exhausted once `now >= reset_ts`. Without a parseable `resets_at`, the
/// bucket only counts while the snapshot is within [`QUOTA_MAX_AGE_SECS`].
fn bucket_group_exhausted_at(
    buckets: &[QuotaBucket],
    model_hint: Option<&str>,
    fetched_at: u64,
    now: u64,
) -> bool {
    let snapshot_fresh = now.saturating_sub(fetched_at) <= QUOTA_MAX_AGE_SECS;
    chosen_window_buckets(buckets, model_hint)
        .into_iter()
        .any(|b| {
            let Some(val) = bucket_value(b) else {
                return false;
            };
            if val >= EXHAUSTED_PCT {
                return false;
            }
            match bucket_reset_ts(b.resets_at.as_deref(), fetched_at) {
                Some(reset_ts) => reset_ts > now,
                None => snapshot_fresh,
            }
        })
}

/// Fallback TTL (seconds) for an in-memory session quota-group exhaustion mark when no provider
/// reset timestamp is known.
pub const SESSION_EXHAUSTED_DEFAULT_TTL_SECS: u64 = 30 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionExhaustedKey {
    store_root: PathBuf,
    account: String,
    family: AccountBackend,
    quota_group: Option<&'static str>,
}

fn session_exhausted() -> &'static Mutex<HashMap<SessionExhaustedKey, u64>> {
    static MAP: OnceLock<Mutex<HashMap<SessionExhaustedKey, u64>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Parses an optional reset timestamp from a provider quota message relative to the current wall
/// clock, capped at [`MAX_COOLDOWN_SECS`].
pub fn parse_reset_time_now(detail: &str) -> Option<u64> {
    let now = now_secs();
    parse_reset_time(detail, now).map(|ts| ts.min(now.saturating_add(MAX_COOLDOWN_SECS)))
}

/// Marks the quota group for `(account, family, model_hint)` exhausted in memory (scoped to
/// `store.root()`) until `expires_at` (unix seconds), or for
/// [`SESSION_EXHAUSTED_DEFAULT_TTL_SECS`] from now when `expires_at` is `None`.
pub fn mark_session_quota_group_exhausted(
    store: &AccountStore,
    account: &str,
    family: AccountBackend,
    model_hint: Option<&str>,
    expires_at: Option<u64>,
) {
    let name = account.trim();
    if name.is_empty() {
        return;
    }
    let until = match expires_at {
        Some(ts) => ts,
        None => now_secs().saturating_add(SESSION_EXHAUSTED_DEFAULT_TTL_SECS),
    };
    let quota_group = super::family_for(family).quota_group_for_model(model_hint);
    let key = SessionExhaustedKey {
        store_root: store.root().to_path_buf(),
        account: name.to_string(),
        family,
        quota_group,
    };
    let mut entries = lock_or_recover(session_exhausted(), "session-exhausted");
    entries
        .entry(key)
        .and_modify(|cur| *cur = (*cur).max(until))
        .or_insert(until);
}

/// Accounts whose cached quota snapshot says they are currently out of quota.
///
/// Reads `quota.json` only (no store lock, no network). Without a model hint the default group
/// and the Gemini group are both checked, because agy defaults to the Claude/GPT group and
/// would otherwise miss an exhausted Gemini group.
pub(super) fn exhausted_accounts(
    store: &AccountStore,
    now: u64,
    model_hint: Option<&str>,
) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = load_quota_snapshots(store)
        .into_iter()
        .filter_map(|(name, snap)| {
            let is_exhausted = match model_hint {
                Some(m) => bucket_group_exhausted_at(&snap.buckets, Some(m), snap.fetched_at, now),
                None => {
                    bucket_group_exhausted_at(&snap.buckets, None, snap.fetched_at, now)
                        || super::all_families().iter().any(|family| {
                            family.spec().quota_groups.iter().any(|group| {
                                bucket_group_exhausted_at(
                                    &snap.buckets,
                                    Some(group.id),
                                    snap.fetched_at,
                                    now,
                                )
                            })
                        })
                }
            };
            is_exhausted.then_some(name)
        })
        .collect();
    let root = store.root();
    let mut entries = lock_or_recover(session_exhausted(), "session-exhausted");
    entries.retain(|entry, expires_at| entry.store_root != root || *expires_at > now);
    for entry in entries.keys() {
        if entry.store_root != root {
            continue;
        }
        let matches = match model_hint {
            Some(m) => {
                super::family_for(entry.family).quota_group_for_model(Some(m)) == entry.quota_group
            }
            None => true,
        };
        if matches {
            out.insert(entry.account.clone());
        }
    }
    out
}

/// Absolute unix time at which a rate-limited account may be used again, when the message says.
pub fn parse_reset_time(detail: &str, now: u64) -> Option<u64> {
    let text = detail.to_ascii_lowercase();
    let retry_after = ["retry-after", "retry after"]
        .into_iter()
        .find_map(|marker| {
            after_marker(&text, marker)
                .first()
                .map(|&(n, rest)| n.saturating_mul(unit_secs(rest).unwrap_or(1)))
        });
    if let Some(secs) = retry_after {
        return Some(now.saturating_add(secs));
    }
    let relative = ["try again in", "resets in", "reset in"]
        .into_iter()
        .find_map(|marker| {
            text.match_indices(marker)
                .find_map(|(i, _)| compound_duration_secs(&text[i + marker.len()..]))
        });
    if let Some(secs) = relative {
        return Some(now.saturating_add(secs));
    }
    find_iso(text.as_bytes(), now).or_else(|| find_unix(&text, now))
}

/// Numbers that follow `marker` (after spaces or colons), each with the text after the number.
fn after_marker<'a>(text: &'a str, marker: &str) -> Vec<(u64, &'a str)> {
    text.match_indices(marker)
        .filter_map(|(i, _)| {
            let rest = text[i + marker.len()..].trim_start_matches(|c: char| c == ' ' || c == ':');
            let len = rest.bytes().take_while(u8::is_ascii_digit).count();
            let value = rest[..len].parse::<u64>().ok()?;
            Some((value, &rest[len..]))
        })
        .collect()
}

/// Seconds per unit word directly after a number; `None` for anything else.
fn unit_secs(rest: &str) -> Option<u64> {
    let rest = rest.trim_start_matches(' ');
    let word_len = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
    unit_word_secs(&rest[..word_len])
}

fn unit_word_secs(word: &str) -> Option<u64> {
    match word {
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600),
        "d" | "day" | "days" => Some(86_400),
        _ => None,
    }
}

/// Total seconds of one or more `<number><unit>` groups such as `2h9m7s`, `2h 9m 7s`,
/// `1 hour 30 minutes` or `2 hours and 3 minutes`. Groups may be separated by spaces, commas or
/// `and`. Parsing stops at the first group that does not parse; `None` when no group parsed.
fn compound_duration_secs(rest: &str) -> Option<u64> {
    let mut rest = rest.trim_start_matches(|c: char| c == ' ' || c == ':');
    let mut total = 0u64;
    let mut groups = 0usize;
    loop {
        let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digit_len == 0 {
            break;
        }
        let Ok(n) = rest[..digit_len].parse::<u64>() else {
            break;
        };
        let after = rest[digit_len..].trim_start_matches(' ');
        let word_len = after.bytes().take_while(u8::is_ascii_alphabetic).count();
        let Some(unit) = unit_word_secs(&after[..word_len]) else {
            break;
        };
        total = total.saturating_add(n.saturating_mul(unit));
        groups += 1;
        rest = after[word_len..].trim_start_matches(|c: char| c == ' ' || c == ',');
        if let Some(tail) = rest.strip_prefix("and ") {
            rest = tail.trim_start_matches(' ');
        }
    }
    (groups > 0).then_some(total)
}

/// First ISO-8601 timestamp with an explicit offset that lies after `now`.
fn find_iso(bytes: &[u8], now: u64) -> Option<u64> {
    (0..bytes.len()).find_map(|i| iso_at(&bytes[i..]).filter(|&ts| ts > now))
}

/// Parses `YYYY-MM-DDTHH:MM[:SS[.fff]]` followed by `Z` or a `+HH:MM` / `-HH:MM` offset.
pub(super) fn iso_at(s: &[u8]) -> Option<u64> {
    let year = digits(s, 0, 4)?;
    expect(s, 4, b'-')?;
    let month = digits(s, 5, 2)?;
    expect(s, 7, b'-')?;
    let day = digits(s, 8, 2)?;
    // The caller lowercases the text, so accept both cases of the separators.
    match s.get(10).copied() {
        Some(b'T' | b't') => {}
        _ => return None,
    }
    let hour = digits(s, 11, 2)?;
    expect(s, 13, b':')?;
    let minute = digits(s, 14, 2)?;
    let mut pos = 16;
    let mut second = 0;
    if s.get(pos) == Some(&b':') {
        second = digits(s, pos + 1, 2)?;
        pos += 3;
        if s.get(pos) == Some(&b'.') {
            pos += 1;
            let start = pos;
            while s.get(pos).is_some_and(u8::is_ascii_digit) {
                pos += 1;
            }
            if pos == start {
                return None;
            }
        }
    }
    let offset = match s.get(pos).copied()? {
        b'Z' | b'z' => 0,
        sign @ (b'+' | b'-') => {
            let hours = digits(s, pos + 1, 2)?;
            expect(s, pos + 3, b':')?;
            let minutes = digits(s, pos + 4, 2)?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let secs = hours * 3600 + minutes * 60;
            if sign == b'+' { secs } else { -secs }
        }
        _ => return None,
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let local = days * 86_400 + hour * 3600 + minute * 60 + second;
    u64::try_from(local - offset).ok()
}

fn digits(s: &[u8], at: usize, len: usize) -> Option<i64> {
    let run = s.get(at..at + len)?;
    if !run.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(run.iter().fold(0, |acc, d| acc * 10 + i64::from(d - b'0')))
}

fn expect(s: &[u8], at: usize, byte: u8) -> Option<()> {
    (s.get(at) == Some(&byte)).then_some(())
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// First standalone 10-digit (seconds) or 13-digit (milliseconds) number after `now`.
fn find_unix(text: &str, now: u64) -> Option<u64> {
    let horizon = now.saturating_add(MAX_FUTURE_TIMESTAMP_SECS);
    text.split(|c: char| !c.is_ascii_digit()).find_map(|run| {
        let value: u64 = run.parse().ok()?;
        let secs = match run.len() {
            10 => value,
            13 => value / 1000,
            _ => return None,
        };
        (secs > now && secs < horizon).then_some(secs)
    })
}

/// Records a quota failure: the account is cooled down until the reset time it reports, or 15
/// minutes when it reports none. Existing longer cooldowns are kept.
pub fn note_failure(store: &AccountStore, account: &str, detail: &str) {
    note_failure_capped(
        store,
        account,
        detail,
        Duration::from_secs(MAX_COOLDOWN_SECS),
    );
}

/// Records a quota failure, capping any inferred cooldown duration at `max`.
///
/// Existing longer cooldowns are kept.
pub fn note_failure_capped(store: &AccountStore, account: &str, detail: &str, max: Duration) {
    note_failure_for_model_capped(store, account, None, detail, max);
}

/// Like [`note_failure`], scoping the cooldown to the model's quota group when the account
/// family has independent per-group quotas (e.g. `agy`'s `gemini` vs `claude/gpt` buckets).
pub fn note_failure_for_model(
    store: &AccountStore,
    account: &str,
    model: Option<&str>,
    detail: &str,
) {
    note_failure_for_model_capped(
        store,
        account,
        model,
        detail,
        Duration::from_secs(MAX_COOLDOWN_SECS),
    );
}

/// Like [`note_failure_capped`], scoping the cooldown to the model's quota group when applicable.
pub fn note_failure_for_model_capped(
    store: &AccountStore,
    account: &str,
    model: Option<&str>,
    detail: &str,
    max: Duration,
) {
    if !is_quota_error(detail) {
        return;
    }
    let max_secs = max.as_secs().min(MAX_COOLDOWN_SECS);
    let now = now_secs();
    let until = parse_reset_time(detail, now)
        .unwrap_or(now.saturating_add(DEFAULT_COOLDOWN_SECS))
        .min(now.saturating_add(max_secs));
    let model_trimmed = model.map(str::trim).filter(|m| !m.is_empty());
    let agy_group = model_trimmed.and_then(|m| {
        let acct = store.get(account).ok().flatten()?;
        super::family_for(acct.backend).quota_group_for_model(Some(m))
    });
    let res = match agy_group {
        Some(group) => set_model_cooldown(store, account, group, until),
        None => set_cooldown(store, account, until),
    };
    if let Err(err) = res {
        tracing::warn!(account, "failed to record account cooldown: {err:#}");
    }
}

fn set_cooldown(store: &AccountStore, account: &str, until: u64) -> anyhow::Result<()> {
    let _guard = store.lock()?;
    let mut state: State = store.load(STATE_FILE)?;
    let current = state.cooldowns.entry(account.to_string()).or_insert(0);
    *current = (*current).max(until);
    store.save(STATE_FILE, &state)
}

fn set_model_cooldown(
    store: &AccountStore,
    account: &str,
    group: &str,
    until: u64,
) -> anyhow::Result<()> {
    let _guard = store.lock()?;
    let mut state: State = store.load(STATE_FILE)?;
    let key = format!("{account}:{group}");
    let current = state.model_cooldowns.entry(key).or_insert(0);
    *current = (*current).max(until);
    store.save(STATE_FILE, &state)
}

/// Adds one finished turn to the account's current hour bucket.
pub fn record_turn(
    store: &AccountStore,
    account: &str,
    usage: Option<TokenUsage>,
    cost_delta_usd: Option<f64>,
) {
    if let Err(err) = record_at(store, account, now_secs(), usage, cost_delta_usd) {
        tracing::warn!(account, "failed to record account usage: {err:#}");
    }
}

pub(super) fn record_at(
    store: &AccountStore,
    account: &str,
    now: u64,
    usage: Option<TokenUsage>,
    cost_delta_usd: Option<f64>,
) -> anyhow::Result<()> {
    let _guard = store.lock()?;
    let mut map: UsageMap = store.load(USAGE_FILE)?;
    let now_hour = now / HOUR_SECS;
    let bucket = map
        .entry(account.to_string())
        .or_default()
        .entry(now_hour)
        .or_default();
    bucket.turns += 1;
    if let Some(usage) = usage {
        bucket.input += usage.input;
        bucket.output += usage.output;
    }
    if let Some(cost) = cost_delta_usd.filter(|c| c.is_finite() && *c > 0.0) {
        bucket.cost_usd += cost;
    }
    for buckets in map.values_mut() {
        buckets.retain(|hour, _| hour + RETAIN_HOURS > now_hour);
    }
    map.retain(|_, buckets| !buckets.is_empty());
    store.save(USAGE_FILE, &map)
}

/// Totals for the 5 hour, 24 hour and 7 day windows ending at `now`.
pub(super) fn windows_at(
    store: &AccountStore,
    account: &str,
    now: u64,
) -> anyhow::Result<[UsageWindow; 3]> {
    let map: UsageMap = store.load(USAGE_FILE)?;
    let now_hour = now / HOUR_SECS;
    let mut windows: [UsageWindow; 3] = Default::default();
    for (hour, bucket) in map.get(account).into_iter().flatten() {
        for (window, span) in windows.iter_mut().zip(WINDOW_HOURS) {
            if hour + span > now_hour {
                window.absorb(bucket);
            }
        }
    }
    Ok(windows)
}

/// Removes an account's usage buckets. Callers must hold the store lock.
pub(super) fn forget_usage(store: &AccountStore, account: &str) -> anyhow::Result<()> {
    let mut map: UsageMap = store.load(USAGE_FILE)?;
    map.remove(account);
    store.save(USAGE_FILE, &map)?;
    let mut quotas: QuotaMap = store.load(QUOTA_FILE)?;
    if quotas.remove(account).is_some() {
        store.save(QUOTA_FILE, &quotas)?;
    }
    Ok(())
}

/// Remaining quota share (0..=100) implied by `buckets`, or `None` without usable percentages.
///
/// Claude: the minimum of `5h` and `7d`, plus `Opus 7d` / `Sonnet 7d` when `model_hint` names the
/// model. AGY: the `Gemini` group when the hint mentions gemini, else the `Claude/GPT` group
/// (all groups when that group is missing). A disabled bucket counts as 0; buckets with free-form
/// `detail` (balances) and without a percentage are ignored.
pub fn quota_score(buckets: &[QuotaBucket], model_hint: Option<&str>) -> Option<f64> {
    chosen_window_buckets(buckets, model_hint)
        .into_iter()
        .filter_map(bucket_value)
        .reduce(f64::min)
}

/// Remaining share (0..=100) of one bucket; a disabled bucket counts as 0.
fn bucket_value(b: &QuotaBucket) -> Option<f64> {
    if b.disabled {
        return Some(0.0);
    }
    b.remaining_pct
        .filter(|p| p.is_finite())
        .map(|p| p.clamp(0.0, 100.0))
}

/// Per-window remaining quota of one account for a model hint.
///
/// `q5h` / `q7d` are the minimum remaining share (0..=100) over the buckets chosen for the hint
/// (same selection as [`quota_score`]); `reset_7d_at` is the unix time at which the binding 7d
/// bucket resets, when it is known.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct QuotaWindows {
    pub q5h: Option<f64>,
    pub q7d: Option<f64>,
    pub reset_7d_at: Option<u64>,
}

/// Splits the buckets chosen for `model_hint` (see [`quota_score`]) into 5h and 7d windows.
///
/// The minimum of the known windows equals [`quota_score`] for the same inputs. The 7d reset is
/// taken from the binding bucket (lowest remaining share; ties use the earliest parseable
/// reset) and is `None` when absent or unparseable.
pub fn quota_windows(buckets: &[QuotaBucket], model_hint: Option<&str>) -> QuotaWindows {
    let mut out = QuotaWindows::default();
    for b in chosen_window_buckets(buckets, model_hint) {
        let Some(value) = bucket_value(b) else {
            continue;
        };
        let label = b.label.as_str();
        if label == "5h" || label.ends_with(" 5h") {
            out.q5h = Some(out.q5h.map_or(value, |cur| cur.min(value)));
        } else if label == "7d" || label.ends_with(" 7d") {
            let reset = b
                .resets_at
                .as_deref()
                .and_then(|s| iso_at(s.trim().as_bytes()));
            match out.q7d {
                Some(cur) if value > cur => {}
                Some(cur) if value == cur => {
                    out.reset_7d_at = match (out.reset_7d_at, reset) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                }
                _ => {
                    out.q7d = Some(value);
                    out.reset_7d_at = reset;
                }
            }
        }
    }
    out
}

/// Maps a model hint to its AGY quota bucket group (`"gemini"` or `"claude/gpt"`).
///
/// Gemini-family short names (`helium`, `hydrogen`, `neon`, `flash`, `carbon`, `argon`) map to `"gemini"`
/// alongside full `gemini-*` ids; Claude/GPT models (including `sonnet`, `opus`, `gpt-*`) and
/// empty hints map to `"claude/gpt"`.
pub fn agy_quota_group_for_model(model_hint: Option<&str>) -> &'static str {
    let hint = model_hint.unwrap_or("").to_ascii_lowercase();
    if hint.contains("gemini")
        || hint.contains("helium")
        || hint.contains("hydrogen")
        || hint.contains("neon")
        || hint.contains("flash")
        || hint.contains("carbon")
        || hint.contains("argon")
    {
        "gemini"
    } else {
        "claude/gpt"
    }
}

/// The 5h / 7d buckets that count for `model_hint`: Claude plain `5h` / `7d` (plus `Opus 7d` /
/// `Sonnet 7d` when hinted) or the AGY group matching the hint.
fn chosen_window_buckets<'a>(
    buckets: &'a [QuotaBucket],
    model_hint: Option<&str>,
) -> Vec<&'a QuotaBucket> {
    let hint = model_hint.unwrap_or("").to_ascii_lowercase();
    // (prefix, bucket) of every 5h / 7d bucket; the prefix is empty for plain Claude buckets.
    let windows: Vec<(String, &QuotaBucket)> = buckets
        .iter()
        .filter(|b| b.detail.is_none())
        .filter_map(|b| {
            let label = b.label.as_str();
            let prefix = if label == "5h" || label == "7d" {
                ""
            } else {
                label
                    .strip_suffix(" 5h")
                    .or_else(|| label.strip_suffix(" 7d"))?
            };
            Some((prefix.to_ascii_lowercase(), b))
        })
        .collect();
    let is_model = |p: &str| p == "opus" || p == "sonnet";
    let (grouped, plain): (Vec<_>, Vec<_>) = windows
        .into_iter()
        .partition(|(p, _)| !p.is_empty() && !is_model(p));
    if grouped.is_empty() {
        plain
            .into_iter()
            .filter(|(p, _)| p.is_empty() || hint.contains(p.as_str()))
            .map(|(_, b)| b)
            .collect()
    } else {
        let wanted = agy_quota_group_for_model(model_hint);
        let in_group: Vec<&QuotaBucket> = grouped
            .iter()
            .filter(|(p, _)| p.starts_with(wanted))
            .map(|(_, b)| *b)
            .collect();
        if in_group.is_empty() {
            grouped.iter().map(|(_, b)| *b).collect()
        } else {
            in_group
        }
    }
}

/// Snapshots from `quota.json` with percentages re-clamped; unreadable data yields none.
pub(super) fn load_quota_snapshots(store: &AccountStore) -> QuotaMap {
    let mut map: QuotaMap = store.load(QUOTA_FILE).unwrap_or_default();
    for snap in map.values_mut() {
        for bucket in &mut snap.buckets {
            bucket.remaining_pct = bucket
                .remaining_pct
                .filter(|p| p.is_finite())
                .map(|p| p.clamp(0.0, 100.0));
        }
    }
    map
}

/// Quota score per account name for an optional model hint from snapshots no older than
/// [`QUOTA_MAX_AGE_SECS`].
pub(super) fn fresh_quota_scores_for_model(
    store: &AccountStore,
    now: u64,
    model_hint: Option<&str>,
) -> BTreeMap<String, f64> {
    load_quota_snapshots(store)
        .into_iter()
        .filter(|(_, snap)| now.saturating_sub(snap.fetched_at) <= QUOTA_MAX_AGE_SECS)
        .filter_map(|(name, snap)| Some((name, quota_score(&snap.buckets, model_hint)?)))
        .collect()
}

/// Per-window quota per account name for an optional model hint from snapshots no older than
/// [`QUOTA_MAX_AGE_SECS`]. Stale snapshots and snapshots without a usable percentage are absent.
pub(super) fn fresh_quota_windows_for_model(
    store: &AccountStore,
    now: u64,
    model_hint: Option<&str>,
) -> BTreeMap<String, QuotaWindows> {
    quota_windows_for_model(store, now, model_hint, false)
}

/// Last known quota windows for role-candidate weights. Only fresh windows carry a reset
/// timestamp for the urgency boost.
pub(super) fn cached_quota_windows_for_model(
    store: &AccountStore,
    now: u64,
    model_hint: Option<&str>,
) -> BTreeMap<String, QuotaWindows> {
    quota_windows_for_model(store, now, model_hint, true)
}

fn quota_windows_for_model(
    store: &AccountStore,
    now: u64,
    model_hint: Option<&str>,
    include_stale: bool,
) -> BTreeMap<String, QuotaWindows> {
    load_quota_snapshots(store)
        .into_iter()
        .filter_map(|(name, snap)| {
            let fresh = now.saturating_sub(snap.fetched_at) <= QUOTA_MAX_AGE_SECS;
            if !fresh && !include_stale {
                return None;
            }
            let mut windows = quota_windows(&snap.buckets, model_hint);
            if !fresh {
                windows.reset_7d_at = None;
            }
            (windows.q5h.is_some() || windows.q7d.is_some()).then_some((name, windows))
        })
        .collect()
}

/// Stores freshly fetched buckets. Accounts whose fetch came back empty keep their previous
/// snapshot. The store lock is taken only for the write.
pub(super) fn store_quota_snapshot(
    store: &AccountStore,
    results: &[(String, Vec<QuotaBucket>)],
    now: u64,
) -> anyhow::Result<()> {
    if results.iter().all(|(_, buckets)| buckets.is_empty()) {
        return Ok(());
    }
    let _guard = store.lock()?;
    let mut map: QuotaMap = store.load(QUOTA_FILE)?;
    for (name, buckets) in results.iter().filter(|(_, b)| !b.is_empty()) {
        map.insert(
            name.clone(),
            QuotaSnapshot {
                fetched_at: now,
                buckets: buckets.clone(),
            },
        );
    }
    store.save(QUOTA_FILE, &map)
}

/// Test hook: writes a snapshot as if it had been fetched at `fetched_at`.
#[cfg(test)]
pub(crate) fn seed_quota(
    store: &AccountStore,
    name: &str,
    fetched_at: u64,
    buckets: Vec<QuotaBucket>,
) {
    let _guard = store.lock().expect("lock");
    let mut map: QuotaMap = store.load(QUOTA_FILE).expect("load quota");
    map.insert(
        name.to_string(),
        QuotaSnapshot {
            fetched_at,
            buckets,
        },
    );
    store.save(QUOTA_FILE, &map).expect("save quota");
}

fn refreshing() -> &'static Mutex<HashSet<(PathBuf, String)>> {
    static REFRESHING: OnceLock<Mutex<HashSet<(PathBuf, String)>>> = OnceLock::new();
    REFRESHING.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Marks one account as being refreshed until dropped.
struct RefreshClaim(Option<(PathBuf, String)>);

impl RefreshClaim {
    /// `None` when another task already refreshes this account.
    fn try_take(store: &AccountStore, name: &str) -> Option<Self> {
        let key = (store.root().to_path_buf(), name.to_string());
        let mut set = lock_or_recover(refreshing(), "quota-refreshing");
        set.insert(key.clone()).then(|| Self(Some(key)))
    }
}

impl Drop for RefreshClaim {
    fn drop(&mut self) {
        if let Some(key) = self.0.take() {
            lock_or_recover(refreshing(), "quota-refreshing").remove(&key);
        }
    }
}

/// Refreshes the quota snapshots of usable accounts of `family` older than `max_age`.
///
/// Single-flight per account, bounded to 3 seconds, accounts fetched in parallel. Failures leave
/// existing snapshots untouched and log only the account name. A no-op under `cfg!(test)`.
pub async fn refresh_quota_cache(store: &AccountStore, family: AccountBackend, max_age: Duration) {
    if cfg!(test) {
        return;
    }
    let (Ok(accounts), Ok(state)) = (store.list(), store.load::<State>(STATE_FILE)) else {
        return;
    };
    let snapshots = load_quota_snapshots(store);
    let now = now_secs();
    let mut set = tokio::task::JoinSet::new();
    for account in accounts
        .into_iter()
        .filter(|a| a.backend == family && is_account_usable(a, &state, now, &[]))
        .filter(|a| {
            snapshots
                .get(&a.name)
                .is_none_or(|s| now.saturating_sub(s.fetched_at) >= max_age.as_secs())
        })
    {
        let Some(claim) = RefreshClaim::try_take(store, &account.name) else {
            continue;
        };
        let store = store.clone();
        set.spawn(async move {
            let _claim = claim;
            let buckets = match super::family_for(account.backend)
                .fetch_quota(&store, &account)
                .await
                .outcome
            {
                FetchOutcome::Fresh(buckets) | FetchOutcome::Stale { value: buckets, .. } => {
                    buckets
                }
                FetchOutcome::Unavailable(_) | FetchOutcome::Skipped(_) => Vec::new(),
            };
            (account.name, buckets)
        });
    }
    let mut results = Vec::new();
    // Dropping the set on timeout aborts the stragglers and releases their claims.
    let _ = tokio::time::timeout(QUOTA_REFRESH_TIMEOUT, async {
        while let Some(done) = set.join_next().await {
            if let Ok(item) = done {
                results.push(item);
            }
        }
    })
    .await;
    drop(set);
    for (name, buckets) in &results {
        if buckets.is_empty() {
            tracing::warn!(account = %name, "quota refresh failed");
        }
    }
    if store_quota_snapshot(store, &results, now_secs()).is_err() {
        tracing::warn!("quota cache write failed");
    }
}

/// Usage of every account, or of one named account.
pub async fn usage_report(
    store: &AccountStore,
    name: Option<&str>,
) -> anyhow::Result<Vec<AccountUsage>> {
    // The OpenCode DeepSeek aliases never error: an unconfigured key yields an empty report.
    // A registered account with the same name still wins.
    if let Some(alias) =
        name.filter(|n| matches!(*n, "opencode" | "deepseek" | "opencode/deepseek"))
    {
        if store.get(alias)?.is_none() {
            return Ok(fetch_opencode_deepseek_usage().await.into_iter().collect());
        }
    }
    let accounts = match name {
        Some(name) => vec![
            store
                .get(name)?
                .with_context(|| format!("unknown account `{name}`"))?,
        ],
        None => store.list()?,
    };
    let now = now_secs();
    let state: State = store.load(STATE_FILE)?;
    let snapshots = load_quota_snapshots(store);
    let total = accounts.len();
    let mut set = tokio::task::JoinSet::new();
    for (idx, account) in accounts.into_iter().enumerate() {
        let [last_5h, day, week] = windows_at(store, &account.name, now)?;
        let cooldown_until = state.effective_summary_cooldown(&account.name, now);
        let cached = snapshots.get(&account.name).cloned();
        let store = store.clone();
        set.spawn(async move {
            // `live` holds only freshly fetched buckets: cached ones must not be re-stamped.
            let result = super::family_for(account.backend)
                .fetch_quota(&store, &account)
                .await;
            let (native, quotas, quota_note, live) = if let Some(native) = result.native {
                let live = match result.outcome {
                    FetchOutcome::Fresh(buckets) => buckets,
                    _ => Vec::new(),
                };
                (Some(native), live.clone(), None, live)
            } else {
                let live = match &result.outcome {
                    FetchOutcome::Fresh(buckets) => buckets.clone(),
                    _ => Vec::new(),
                };
                let outcome = with_cached_fallback(result.outcome, cached.as_ref(), now);
                let (quotas, note) = quota_view(outcome);
                (None, quotas, note, live)
            };
            let name = account.name.clone();
            let usage = AccountUsage {
                priority: account.priority,
                name: account.name,
                backend: account.backend,
                enabled: account.enabled,
                tags: account.tags,
                last_5h,
                day,
                week,
                cooldown_until,
                native,
                quotas,
                provider_label: None,
                quota_note,
            };
            (idx, name, live, usage)
        });
    }
    let deepseek_handle = if name.is_none() {
        Some(tokio::spawn(fetch_opencode_deepseek_usage()))
    } else {
        None
    };
    let mut ordered: Vec<Option<AccountUsage>> = vec![None; total];
    let mut fetched: Vec<(String, Vec<QuotaBucket>)> = Vec::with_capacity(total);
    while let Some(joined) = set.join_next().await {
        if let Ok((idx, acc_name, live, usage)) = joined {
            fetched.push((acc_name, live));
            if let Some(slot) = ordered.get_mut(idx) {
                *slot = Some(usage);
            }
        }
    }
    let mut report: Vec<AccountUsage> = ordered.into_iter().flatten().collect();
    if store_quota_snapshot(store, &fetched, now_secs()).is_err() {
        tracing::warn!("quota cache write failed");
    }
    if let Some(handle) = deepseek_handle
        && let Ok(Some(ds)) = handle.await
    {
        report.push(ds);
    }
    Ok(report)
}

const DEEPSEEK_BALANCE_URL: &str = "https://api.deepseek.com/user/balance";
const DEEPSEEK_TIMEOUT: Duration = Duration::from_secs(8);
const DEEPSEEK_MAX_BYTES: usize = 64 * 1024;

/// DeepSeek balance for the key OpenCode stores (or `DEEPSEEK_API_KEY`). Any failure yields
/// `None`; the key is never logged or returned.
async fn fetch_opencode_deepseek_usage() -> Option<AccountUsage> {
    if cfg!(test) {
        return None;
    }
    let key = read_opencode_deepseek_key().await?;
    let url = harness_core::httpc::Url::parse(DEEPSEEK_BALANCE_URL).ok()?;
    let addrs = url.resolve_with_timeout(DEEPSEEK_TIMEOUT).await.ok()?;
    let headers = [
        ("Authorization".to_string(), format!("Bearer {key}")),
        ("Accept".to_string(), "application/json".to_string()),
    ];
    let resp = harness_core::httpc::request_with_timeout(
        &url,
        &addrs,
        "GET",
        &headers,
        &[],
        DEEPSEEK_TIMEOUT,
        DEEPSEEK_MAX_BYTES,
    )
    .await
    .ok()?;
    if !(200..300).contains(&resp.status) {
        return None;
    }
    let val = serde_json::from_slice::<serde_json::Value>(&resp.body).ok()?;
    let quotas = parse_deepseek_balance_json(&val);
    (!quotas.is_empty()).then(|| AccountUsage {
        name: "opencode/deepseek".to_string(),
        backend: AccountBackend::Agy,
        provider_label: Some("opencode".to_string()),
        enabled: true,
        tags: BTreeSet::new(),
        last_5h: UsageWindow::default(),
        day: UsageWindow::default(),
        week: UsageWindow::default(),
        cooldown_until: None,
        native: None,
        quotas,
        priority: DEFAULT_PRIORITY,
        quota_note: None,
    })
}

/// `$XDG_DATA_HOME/opencode/auth.json`, falling back to `$HOME/.local/share/opencode/auth.json`.
fn opencode_auth_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir).join("opencode/auth.json"));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".local/share/opencode/auth.json"))
}

/// The DeepSeek key from OpenCode's auth file, else from `DEEPSEEK_API_KEY`.
async fn read_opencode_deepseek_key() -> Option<String> {
    let path = opencode_auth_path()?;
    let from_file = tokio::task::spawn_blocking(move || std::fs::read(&path))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|val| {
            val.pointer("/deepseek/key")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .filter(|key| !key.is_empty());
    from_file.or_else(|| {
        std::env::var("DEEPSEEK_API_KEY")
            .ok()
            .filter(|k| !k.is_empty())
    })
}

/// Balance rows from a DeepSeek `GET /user/balance` response, one per currency. Amounts arrive
/// as strings; numbers are accepted too.
pub fn parse_deepseek_balance_json(val: &serde_json::Value) -> Vec<QuotaBucket> {
    let disabled = !val
        .get("is_available")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let Some(infos) = val
        .get("balance_infos")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let multi = infos.len() > 1;
    infos
        .iter()
        .filter_map(|info| {
            let currency = info.get("currency").and_then(serde_json::Value::as_str)?;
            let symbol = match currency {
                "USD" => "$",
                "CNY" => "¥",
                _ => "",
            };
            let amount = |key: &str| json_amount(info.get(key));
            let (total, granted, topped) = (
                amount("total_balance"),
                amount("granted_balance"),
                amount("topped_up_balance"),
            );
            Some(QuotaBucket {
                label: if multi {
                    format!("DeepSeek ({currency})")
                } else {
                    "DeepSeek Balance".to_string()
                },
                remaining_pct: None,
                resets_at: None,
                disabled,
                detail: Some(format!(
                    "{symbol}{total} {currency} (topped up: {symbol}{topped}, granted: {symbol}{granted})"
                )),
            })
        })
        .collect()
}

/// A JSON amount as text: strings verbatim, numbers as written, anything else `?`.
fn json_amount(val: Option<&serde_json::Value>) -> String {
    match val {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => "?".to_string(),
    }
}

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_USAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
const CLAUDE_USAGE_MAX_BYTES: usize = 256 * 1024;

/// Claude subscription quota buckets from the OAuth usage endpoint; empty on any failure. See
/// [`fetch_claude_oauth_usage_outcome`] for the reason.
pub async fn fetch_claude_oauth_usage(store: &AccountStore, account: &Account) -> Vec<QuotaBucket> {
    match fetch_claude_oauth_usage_outcome(store, account).await {
        FetchOutcome::Fresh(buckets) | FetchOutcome::Stale { value: buckets, .. } => buckets,
        FetchOutcome::Unavailable(_) | FetchOutcome::Skipped(_) => Vec::new(),
    }
}

/// Like [`fetch_claude_oauth_usage`], but keeps why nothing was fetched. The token is never
/// logged or returned. A rejected token (401/403) makes the Claude CLI refresh its credentials
/// (`claude auth status`, zero LLM tokens), then the request is retried once with whatever token
/// is on disk afterwards. No request is sent under `cfg!(test)`.
pub async fn fetch_claude_oauth_usage_outcome(
    store: &AccountStore,
    account: &Account,
) -> FetchOutcome<Vec<QuotaBucket>> {
    let Some(token) = read_claude_access_token(store, account).await else {
        return FetchOutcome::Skipped(SkipReason::NoCredentials);
    };
    if cfg!(test) {
        return FetchOutcome::Skipped(SkipReason::Test);
    }
    let mut response = request_claude_oauth_usage(&token).await;
    if matches!(response, Ok((401 | 403, _))) {
        let _ = super::isolation::check(store, account).await;
        if let Some(fresh) = read_claude_access_token(store, account).await {
            response = request_claude_oauth_usage(&fresh).await;
        }
    }
    claude_usage_outcome(response)
}

/// Classifies the final response of the usage endpoint.
pub(super) fn claude_usage_outcome(
    response: Result<(u16, Vec<u8>), FetchFailure>,
) -> FetchOutcome<Vec<QuotaBucket>> {
    let failure = match response {
        Ok((status, body)) if (200..300).contains(&status) => {
            match serde_json::from_slice::<serde_json::Value>(&body) {
                Ok(val) => return FetchOutcome::Fresh(parse_claude_oauth_usage_json(&val)),
                Err(_) => FetchFailure::Parse,
            }
        }
        Ok((401 | 403, _)) => FetchFailure::Unauthorized,
        // `httpc` does not expose response headers, so there is no `Retry-After` to read.
        Ok((429, _)) => FetchFailure::RateLimited {
            retry_after_secs: None,
        },
        Ok((status, _)) => FetchFailure::Http(status),
        Err(failure) => failure,
    };
    FetchOutcome::Unavailable(failure)
}

/// Replaces a failed fetch with the buckets of the account's last snapshot, when it has any.
pub(super) fn with_cached_fallback(
    outcome: FetchOutcome<Vec<QuotaBucket>>,
    snapshot: Option<&QuotaSnapshot>,
    now: u64,
) -> FetchOutcome<Vec<QuotaBucket>> {
    match (outcome, snapshot) {
        (FetchOutcome::Unavailable(why), Some(snap)) if !snap.buckets.is_empty() => {
            FetchOutcome::Stale {
                value: snap.buckets.clone(),
                age_secs: now.saturating_sub(snap.fetched_at),
                why,
            }
        }
        (outcome, _) => outcome,
    }
}

/// The buckets to show for an outcome and the note explaining them, if one is needed.
pub(super) fn quota_view(
    outcome: FetchOutcome<Vec<QuotaBucket>>,
) -> (Vec<QuotaBucket>, Option<String>) {
    match outcome {
        FetchOutcome::Fresh(buckets) => (buckets, None),
        FetchOutcome::Stale {
            value,
            age_secs,
            why,
        } => (
            value,
            Some(format!("stale ({}m · {})", age_secs / 60, why.code())),
        ),
        FetchOutcome::Unavailable(why) => {
            (Vec::new(), Some(format!("unavailable ({})", why.code())))
        }
        FetchOutcome::Skipped(SkipReason::NoCredentials) => (
            Vec::new(),
            Some("quota unavailable: no_credentials".to_string()),
        ),
        FetchOutcome::Skipped(SkipReason::Test | SkipReason::Disabled) => (Vec::new(), None),
    }
}

/// The OAuth access token in an account's `.credentials.json`, if present.
async fn read_claude_access_token(store: &AccountStore, account: &Account) -> Option<String> {
    let path = store.home(&account.name).join(".credentials.json");
    let raw = tokio::task::spawn_blocking(move || std::fs::read(&path))
        .await
        .ok()
        .and_then(Result::ok)?;
    let creds = serde_json::from_slice::<serde_json::Value>(&raw).ok()?;
    creds
        .pointer("/claudeAiOauth/accessToken")
        .and_then(serde_json::Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// `httpc` errors are untyped; only their text tells a timeout from other network failures.
fn transport_failure(err: &anyhow::Error) -> FetchFailure {
    if format!("{err:#}").contains("timed out") {
        FetchFailure::Timeout
    } else {
        FetchFailure::Network
    }
}

/// Builds the `User-Agent` header matching the locally installed `claude` CLI
/// (`claude-cli/<version> (external, cli)`), cached once per process.
fn claude_cli_user_agent() -> &'static str {
    static UA: OnceLock<String> = OnceLock::new();
    UA.get_or_init(|| {
        let ver = if cfg!(test) {
            None
        } else {
            std::process::Command::new("claude")
                .arg("--version")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| s.split_whitespace().next().map(str::to_string))
                .filter(|v| {
                    !v.is_empty()
                        && v.len() <= 32
                        && v.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
                })
        };
        format!(
            "claude-cli/{} (external, cli)",
            ver.as_deref().unwrap_or("2.1.339")
        )
    })
}

/// Raw status and body of one GET to the Claude OAuth usage endpoint; `Err` when the request
/// never completed. The token is sent as a header and never logged or returned.
async fn request_claude_oauth_usage(token: &str) -> Result<(u16, Vec<u8>), FetchFailure> {
    let headers = [
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("anthropic-beta".to_string(), "oauth-2025-04-20".to_string()),
        (
            "User-Agent".to_string(),
            claude_cli_user_agent().to_string(),
        ),
        ("x-app".to_string(), "cli".to_string()),
        ("Accept".to_string(), "application/json".to_string()),
    ];
    let url =
        harness_core::httpc::Url::parse(CLAUDE_USAGE_URL).map_err(|_| FetchFailure::Network)?;
    let addrs = url
        .resolve_with_timeout(CLAUDE_USAGE_TIMEOUT)
        .await
        .map_err(|err| transport_failure(&err))?;
    let resp = harness_core::httpc::request_with_timeout(
        &url,
        &addrs,
        "GET",
        &headers,
        &[],
        CLAUDE_USAGE_TIMEOUT,
        CLAUDE_USAGE_MAX_BYTES,
    )
    .await
    .map_err(|err| transport_failure(&err))?;
    Ok((resp.status, resp.body))
}

/// Default idle time before an enabled account is refreshed: 4 hours.
pub const DEFAULT_ACCOUNT_REFRESH_IDLE_SECS: u64 = 4 * 3600;

/// Last `isolation::check` per account name in this process, as unix seconds.
fn refresh_log() -> &'static Mutex<HashMap<String, u64>> {
    static LOG: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mark_refreshed(account: &str) {
    lock_or_recover(refresh_log(), "account-refresh-log").insert(account.to_string(), now_secs());
}

/// Health status of a single enabled account (never retains raw CLI output or credentials).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountHealth {
    pub name: String,
    pub backend: AccountBackend,
    pub logged_in: bool,
    /// Unix timestamp in seconds when the Claude login expires (`None` for AGY or when absent).
    pub login_expires_at: Option<u64>,
}

/// Classifies the output of an `isolation::check` command (`claude auth status` / `agy usage` /
/// `codex login status`) into `(logged_in, login_expires_at)`. Never retains or returns the raw
/// `detail` string.
pub fn classify_check(backend: AccountBackend, success: bool, detail: &str) -> (bool, Option<u64>) {
    super::family_for(backend).classify_health(success, detail)
}

/// Probes every enabled account with the zero-LLM-token [`super::isolation::check`], extracts
/// Claude `loginExpiresAt` when present (discarding the raw detail), and records each probe in the
/// in-process refresh log so [`refresh_idle_accounts`] does not double-run. Never spawns host
/// processes under `cfg!(test)`.
pub async fn probe_account_health(store: &AccountStore) -> Vec<AccountHealth> {
    if cfg!(test) {
        return Vec::new();
    }
    let Ok(accounts) = store.list() else {
        return Vec::new();
    };
    let mut results = Vec::new();
    for account in accounts.into_iter().filter(|a| a.enabled) {
        let (logged_in, login_expires_at) = match super::isolation::check(store, &account).await {
            Ok(report) => classify_check(account.backend, report.logged_in, &report.detail),
            Err(_) => (false, None),
        };
        mark_refreshed(&account.name);
        results.push(AccountHealth {
            name: account.name,
            backend: account.backend,
            logged_in,
            login_expires_at,
        });
    }
    results
}

/// Refreshes the credentials of enabled accounts that have been idle for `idle_secs`, using the
/// zero-token `isolation::check` (`claude auth status` / `agy usage`). An account counts as active
/// when it has a usage bucket or a refresh more recent than the window. Returns how many checks
/// completed successfully. Never sends a prompt, and an unreadable store yields zero. Never
/// spawns host processes under `cfg!(test)`.
pub async fn refresh_idle_accounts(store: &AccountStore, idle_secs: u64) -> usize {
    if cfg!(test) {
        return 0;
    }
    let Ok(accounts) = store.list() else {
        return 0;
    };
    let Ok(usage) = store.load::<UsageMap>(USAGE_FILE) else {
        return 0;
    };
    let mut refreshed = 0;
    for account in accounts.iter().filter(|a| a.enabled) {
        let now = now_secs();
        let last_activity = usage
            .get(&account.name)
            .and_then(|hours| hours.keys().next_back())
            .map(|hour| hour * HOUR_SECS);
        let last_refresh = lock_or_recover(refresh_log(), "account-refresh-log")
            .get(&account.name)
            .copied();
        if !account_needs_refresh(last_activity, last_refresh, now, idle_secs) {
            continue;
        }
        let ok = super::isolation::check(store, account).await.is_ok();
        mark_refreshed(&account.name);
        if ok {
            refreshed += 1;
        }
    }
    refreshed
}

/// Whether an account is idle: its last activity or refresh, whichever is later, is more than
/// `idle_secs` ago. An account with neither on record is idle. Future timestamps count as fresh.
pub(super) fn account_needs_refresh(
    last_activity: Option<u64>,
    last_refresh: Option<u64>,
    now: u64,
    idle_secs: u64,
) -> bool {
    match last_activity.into_iter().chain(last_refresh).max() {
        None => true,
        Some(last) => now.saturating_sub(last) > idle_secs,
    }
}

/// Buckets from the OAuth usage JSON: `five_hour`, `seven_day` and, when non-null, the
/// per-model `seven_day_sonnet` / `seven_day_opus`.
pub fn parse_claude_oauth_usage_json(val: &serde_json::Value) -> Vec<QuotaBucket> {
    const KEYS: [(&str, &str); 4] = [
        ("five_hour", "5h"),
        ("seven_day", "7d"),
        ("seven_day_sonnet", "Sonnet 7d"),
        ("seven_day_opus", "Opus 7d"),
    ];
    KEYS.iter()
        .filter_map(|(key, label)| {
            let obj = val.get(key).filter(|v| v.is_object())?;
            let utilization = obj.get("utilization").and_then(serde_json::Value::as_f64);
            Some(QuotaBucket {
                label: (*label).to_string(),
                remaining_pct: utilization.map(|u| (100.0 - u).clamp(0.0, 100.0)),
                resets_at: obj
                    .get("resets_at")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                disabled: false,
                detail: None,
            })
        })
        .collect()
}

/// Structured quotas from `agy usage --json`, with the human response as a TSV fallback.
pub fn parse_agy_usage_json(raw: &str) -> Option<Vec<QuotaBucket>> {
    let json: serde_json::Value = serde_json::from_str(raw).ok()?;
    let Some(groups) = json["command"]["data"]["groups"]
        .as_array()
        .filter(|groups| !groups.is_empty())
    else {
        return Some(parse_agy_usage_tsv(
            json["response"].as_str().unwrap_or_default(),
        ));
    };

    let mut names = Vec::new();
    let mut rows = Vec::new();
    for group in groups {
        let Some(name) = group["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        let label = shorten_agy_group(name);
        let idx = agy_group_index(&mut names, &label);
        for bucket in buckets {
            let (kind, rank) = match bucket["window"].as_str() {
                Some("5h") => ("5h".to_string(), 0),
                Some("weekly") => ("7d".to_string(), 1),
                _ => shorten_agy_kind(bucket["name"].as_str().unwrap_or_default().trim()),
            };
            if kind.is_empty() {
                continue;
            }
            // An explicit `disabled` marker wins: agy reports `"disabled": true` together with a
            // meaningless `remaining_fraction: 1` for a 5h window suspended by a hit weekly limit.
            let disabled = bucket["disabled"].as_bool() == Some(true)
                || ["status", "value"].iter().any(|&key| {
                    bucket[key]
                        .as_str()
                        .is_some_and(|s| s.trim().eq_ignore_ascii_case("disabled"))
                });
            let remaining_pct = if disabled {
                None
            } else {
                bucket["remaining_fraction"]
                    .as_f64()
                    .filter(|f| f.is_finite())
                    .map(|fraction| (fraction * 100.0).clamp(0.0, 100.0))
            };
            let resets_at = bucket["reset_time"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            rows.push((
                idx,
                rank,
                QuotaBucket {
                    label: format!("{label} {kind}"),
                    remaining_pct,
                    resets_at,
                    disabled,
                    detail: None,
                },
            ));
        }
    }
    rows.sort_by_key(|(idx, rank, _)| (*idx, *rank));
    Some(rows.into_iter().map(|(_, _, bucket)| bucket).collect())
}

fn agy_group_index(groups: &mut Vec<String>, group: &str) -> usize {
    groups.iter().position(|g| g == group).unwrap_or_else(|| {
        groups.push(group.to_owned());
        groups.len() - 1
    })
}

/// Buckets from `agy usage` tab-separated output: `group<TAB>kind<TAB>value<TAB>reset`.
/// Groups keep their first-seen order; within a group `5h` precedes `7d`.
pub fn parse_agy_usage_tsv(raw: &str) -> Vec<QuotaBucket> {
    let mut groups: Vec<String> = Vec::new();
    let mut rows: Vec<(usize, u8, QuotaBucket)> = Vec::new();
    for line in raw.lines() {
        let cols: Vec<&str> = line.split('\t').map(str::trim).collect();
        if cols.len() < 3 || cols[0].is_empty() || cols[1].is_empty() {
            continue;
        }
        let group = shorten_agy_group(cols[0]);
        let (kind, rank) = shorten_agy_kind(cols[1]);
        let value = cols[2].to_ascii_lowercase();
        let disabled = value == "disabled";
        let remaining_pct = if disabled {
            None
        } else {
            match value.trim_end_matches('%').trim().parse::<f64>() {
                Ok(p) if p.is_finite() => Some(p.clamp(0.0, 100.0)),
                _ => continue,
            }
        };
        let resets_at = cols
            .get(3)
            .filter(|s| !s.is_empty())
            .map(|s| (*s).to_string());
        let idx = agy_group_index(&mut groups, &group);
        rows.push((
            idx,
            rank,
            QuotaBucket {
                label: format!("{group} {kind}"),
                remaining_pct,
                resets_at,
                disabled,
                detail: None,
            },
        ));
    }
    rows.sort_by_key(|(idx, rank, _)| (*idx, *rank));
    rows.into_iter().map(|(_, _, bucket)| bucket).collect()
}

/// Formats an AGY usage fetch failure for `AccountUsage.native`, redacting any secrets embedded
/// in the error chain.
pub(super) fn format_agy_unavailable_native(err: &anyhow::Error) -> String {
    redact_secrets(&format!("unavailable: {err:#}"))
}

fn shorten_agy_group(name: &str) -> String {
    if name.eq_ignore_ascii_case("gemini models") {
        return "Gemini".to_string();
    }
    if name.eq_ignore_ascii_case("claude and gpt models") {
        return "Claude/GPT".to_string();
    }
    let base = name
        .strip_suffix(" models")
        .or_else(|| name.strip_suffix(" Models"))
        .unwrap_or(name);
    base.replace(" and ", "/")
}

fn shorten_agy_kind(kind: &str) -> (String, u8) {
    let lower = kind.to_ascii_lowercase();
    if lower.contains("five hour") || lower.contains("5 hour") {
        ("5h".to_string(), 0)
    } else if lower.contains("weekly") || lower.contains("7 day") {
        ("7d".to_string(), 1)
    } else {
        let trimmed = kind
            .strip_suffix(" Remaining")
            .unwrap_or(kind)
            .trim_end_matches(" Limit");
        (trimmed.to_string(), 2)
    }
}

/// Human duration until an ISO-8601 timestamp (`Z` or `±HH:MM`), e.g. `5d 21h`. `None` when the
/// timestamp is unparseable or not in the future.
pub fn format_reset_in(resets_at: &str, now_unix: u64) -> Option<String> {
    let ts = iso_at(resets_at.trim().as_bytes())?;
    (ts > now_unix).then(|| format_duration(ts - now_unix))
}

fn format_duration(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{}m", m.max(1))
    }
}

/// Ten-cell bar for the share still available, e.g. `[█████████░]`.
pub fn format_quota_bar(remaining_pct: f64) -> String {
    let pct = if remaining_pct.is_finite() {
        remaining_pct.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let filled = (pct / 10.0).round() as usize;
    format!("[{}{}]", "█".repeat(filled), "░".repeat(10 - filled))
}

/// Quota group of a bucket label: `Gemini 5h` → `Gemini`, `5h` → `` (ungrouped).
fn quota_group(bucket: &QuotaBucket) -> &str {
    if bucket.detail.is_some() {
        return "";
    }
    bucket
        .label
        .rsplit_once(' ')
        .filter(|(_, window)| matches!(*window, "5h" | "7d"))
        .map(|(group, _)| group)
        .unwrap_or("")
}

/// Short provider suffix for a quota group: `Gemini` → `gemini`, `Claude/GPT` → `claude`.
fn quota_group_slug(group: &str) -> String {
    group
        .split(['/', ' '])
        .next()
        .unwrap_or(group)
        .to_ascii_lowercase()
}

/// Aligned, human-readable report of accounts, their quota buckets and optional local usage.
///
/// Accounts whose buckets fall into several quota groups (agy: `Gemini`, `Claude/GPT`) are shown
/// as one block per group, e.g. `efe (agy/gemini)` and `efe (agy/claude)`, because each group is
/// a separate quota.
pub fn format_account_usage_text(rows: &[AccountUsage], now_unix: u64, show_local: bool) -> String {
    let mut out = String::new();
    for row in rows {
        let state = if row.enabled { "enabled" } else { "disabled" };
        let provider = row
            .provider_label
            .as_deref()
            .unwrap_or_else(|| row.backend.label());
        let note = row.quota_note.as_deref();
        let stale = !row.quotas.is_empty() && note.is_some_and(|s| s.starts_with("stale"));
        let display = |b: &QuotaBucket| match b.label.as_str() {
            l @ ("5h" | "7d") => format!("{l} Limit"),
            l => l.to_string(),
        };
        let width = row
            .quotas
            .iter()
            .map(|b| display(b).chars().count())
            .max()
            .unwrap_or(0)
            .max(16)
            + 2;
        let mut groups: Vec<(&str, Vec<&QuotaBucket>)> = Vec::new();
        for bucket in &row.quotas {
            let group = quota_group(bucket);
            match groups.iter_mut().find(|(g, _)| *g == group) {
                Some((_, list)) => list.push(bucket),
                None => groups.push((group, vec![bucket])),
            }
        }
        if groups.is_empty() {
            groups.push(("", Vec::new()));
        }
        let split = groups.iter().filter(|(g, _)| !g.is_empty()).count() > 1;
        if !split {
            // One quota (or none): keep a single block in the original bucket order.
            groups = vec![("", row.quotas.iter().collect())];
        }
        for (group, buckets) in &groups {
            let header_provider = if split && !group.is_empty() {
                format!("{provider}/{}", quota_group_slug(group))
            } else {
                provider.to_string()
            };
            out.push_str(&format!("{} ({header_provider}) [{state}]", row.name));
            if stale {
                out.push_str(" (stale)");
            }
            out.push('\n');
            for bucket in buckets {
                let label = display(bucket);
                if let Some(detail) = bucket.detail.as_deref() {
                    let unavailable = if bucket.disabled {
                        " (unavailable)"
                    } else {
                        ""
                    };
                    out.push_str(&format!("  {label:<18}{detail}{unavailable}\n"));
                    continue;
                }
                let pad = " ".repeat(width.saturating_sub(label.chars().count()));
                if bucket.disabled {
                    out.push_str(&format!("  {label}{pad}disabled\n"));
                    continue;
                }
                let Some(pct) = bucket.remaining_pct else {
                    out.push_str(&format!("  {label}{pad}unknown\n"));
                    continue;
                };
                out.push_str(&format!(
                    "  {label}{pad}{} {:>3}% left",
                    format_quota_bar(pct),
                    pct.round() as i64
                ));
                if let Some(reset) = bucket
                    .resets_at
                    .as_deref()
                    .and_then(|r| format_reset_in(r, now_unix))
                {
                    out.push_str(&format!("  (resets in {reset})"));
                }
                out.push('\n');
            }
        }
        if let Some(note) = note.filter(|_| row.quotas.is_empty()) {
            out.push_str(&format!("  quota: {note}\n"));
        }
        // Provider-backed rows with no local turns have nothing to say about local usage. The 7 day
        // window contains the other two, so zero turns there means zero everywhere.
        let hide_local = row.provider_label.is_some() && row.week.turns == 0;
        if show_local && !hide_local {
            let w =
                |name: &str, u: &UsageWindow| format!("{name}: {}t/${:.2}", u.turns, u.cost_usd);
            let pad = " ".repeat(width.saturating_sub("Local".len()));
            out.push_str(&format!(
                "  Local{pad}{} · {} · {}\n",
                w("5h", &row.last_5h),
                w("24h", &row.day),
                w("7d", &row.week)
            ));
        }
        if let Some(until) = row.cooldown_until.filter(|&u| u > now_unix) {
            let pad = " ".repeat(width.saturating_sub("Cooldown".len()));
            out.push_str(&format!(
                "  Cooldown{pad}rate-limited, resets in {}\n",
                format_duration(until - now_unix)
            ));
        }
        let native = row.native.as_deref().filter(|s| !s.trim().is_empty());
        if let (true, Some(native)) = (row.quotas.is_empty(), native) {
            out.push_str("  Native:\n");
            for line in native.lines().take(8) {
                out.push_str(&format!("    {line}\n"));
            }
        }
    }
    out
}
