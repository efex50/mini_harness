//! Quota-error detection, cooldowns and per-account token and cost windows.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use super::isolation::{launch_plan, run_isolated};
use super::{Account, AccountBackend, AccountStore, STATE_FILE, State, USAGE_FILE, now_secs};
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
}

/// Account name to unix hour to totals.
type UsageMap = BTreeMap<String, BTreeMap<u64, UsageWindow>>;

/// Whether an error message describes a quota or rate limit.
pub fn is_quota_error(detail: &str) -> bool {
    let text = detail.to_ascii_lowercase();
    QUOTA_MARKERS.iter().any(|marker| text.contains(*marker))
        || text.replace("disk quota", "").contains("quota")
        || has_standalone_429(&text)
}

fn has_standalone_429(text: &str) -> bool {
    text.match_indices("429").any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + 3..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric())
            && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    })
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
    let relative = after_marker(&text, "try again in")
        .into_iter()
        .find_map(|(n, rest)| n.checked_mul(unit_secs(rest)?));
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
    match &rest[..word_len] {
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600),
        _ => None,
    }
}

/// First ISO-8601 timestamp with an explicit offset that lies after `now`.
fn find_iso(bytes: &[u8], now: u64) -> Option<u64> {
    (0..bytes.len()).find_map(|i| iso_at(&bytes[i..]).filter(|&ts| ts > now))
}

/// Parses `YYYY-MM-DDTHH:MM[:SS[.fff]]` followed by `Z` or a `+HH:MM` / `-HH:MM` offset.
fn iso_at(s: &[u8]) -> Option<u64> {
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
    if !is_quota_error(detail) {
        return;
    }
    let now = now_secs();
    let until = parse_reset_time(detail, now)
        .unwrap_or(now.saturating_add(DEFAULT_COOLDOWN_SECS))
        .min(now.saturating_add(MAX_COOLDOWN_SECS));
    if let Err(err) = set_cooldown(store, account, until) {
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
    store.save(USAGE_FILE, &map)
}

/// Usage of every account, or of one named account.
pub async fn usage_report(
    store: &AccountStore,
    name: Option<&str>,
) -> anyhow::Result<Vec<AccountUsage>> {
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
    let mut report = Vec::with_capacity(accounts.len());
    for account in accounts {
        let [last_5h, day, week] = windows_at(store, &account.name, now)?;
        let (native, quotas) = match account.backend {
            AccountBackend::Claude => (None, fetch_claude_oauth_usage(store, &account).await),
            AccountBackend::Agy => match agy_usage(store, &account).await {
                Ok(output) => {
                    let quotas = parse_agy_usage_tsv(&output);
                    (Some(output), quotas)
                }
                Err(err) => (Some(format!("unavailable: {err:#}")), Vec::new()),
            },
        };
        let cooldown_until = state
            .cooldowns
            .get(&account.name)
            .copied()
            .filter(|&until| until > now);
        report.push(AccountUsage {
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
        });
    }
    Ok(report)
}

async fn agy_usage(store: &AccountStore, account: &Account) -> anyhow::Result<String> {
    let plan = launch_plan(
        store,
        Some(account),
        "agy".to_string(),
        vec!["usage".to_string()],
    )
    .await?;
    let (_, output) = run_isolated(&plan).await?;
    Ok(output)
}

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_USAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
const CLAUDE_USAGE_MAX_BYTES: usize = 256 * 1024;

/// Claude subscription quota buckets from the OAuth usage endpoint. Any failure (missing
/// credentials, network, bad payload) yields no buckets; the token is never logged or returned.
pub async fn fetch_claude_oauth_usage(store: &AccountStore, account: &Account) -> Vec<QuotaBucket> {
    let path = store.home(&account.name).join(".credentials.json");
    let Some(raw) = tokio::task::spawn_blocking(move || std::fs::read(&path))
        .await
        .ok()
        .and_then(Result::ok)
    else {
        return Vec::new();
    };
    let Ok(creds) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(token) = creds
        .pointer("/claudeAiOauth/accessToken")
        .and_then(serde_json::Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return Vec::new();
    };
    let headers = [
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("anthropic-beta".to_string(), "oauth-2025-04-20".to_string()),
        ("User-Agent".to_string(), "mini_harness".to_string()),
    ];
    let Ok(url) = harness_core::httpc::Url::parse(CLAUDE_USAGE_URL) else {
        return Vec::new();
    };
    let Ok(addrs) = url.resolve_with_timeout(CLAUDE_USAGE_TIMEOUT).await else {
        return Vec::new();
    };
    let Ok(resp) = harness_core::httpc::request_with_timeout(
        &url,
        &addrs,
        "GET",
        &headers,
        &[],
        CLAUDE_USAGE_TIMEOUT,
        CLAUDE_USAGE_MAX_BYTES,
    )
    .await
    else {
        return Vec::new();
    };
    if !(200..300).contains(&resp.status) {
        return Vec::new();
    }
    serde_json::from_slice::<serde_json::Value>(&resp.body)
        .map(|v| parse_claude_oauth_usage_json(&v))
        .unwrap_or_default()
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
            })
        })
        .collect()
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
        let idx = groups.iter().position(|g| *g == group).unwrap_or_else(|| {
            groups.push(group.clone());
            groups.len() - 1
        });
        rows.push((
            idx,
            rank,
            QuotaBucket {
                label: format!("{group} {kind}"),
                remaining_pct,
                resets_at,
                disabled,
            },
        ));
    }
    rows.sort_by_key(|(idx, rank, _)| (*idx, *rank));
    rows.into_iter().map(|(_, _, bucket)| bucket).collect()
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

/// Aligned, human-readable report of accounts, their quota buckets and local usage.
pub fn format_account_usage_text(rows: &[AccountUsage], now_unix: u64) -> String {
    let mut out = String::new();
    for row in rows {
        let state = if row.enabled { "enabled" } else { "disabled" };
        out.push_str(&format!(
            "{} ({}) [{state}]\n",
            row.name,
            row.backend.label()
        ));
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
        for bucket in &row.quotas {
            let label = display(bucket);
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
        let w = |name: &str, u: &UsageWindow| format!("{name}: {}t/${:.2}", u.turns, u.cost_usd);
        let pad = " ".repeat(width.saturating_sub("Local".len()));
        out.push_str(&format!(
            "  Local{pad}{} · {} · {}\n",
            w("5h", &row.last_5h),
            w("24h", &row.day),
            w("7d", &row.week)
        ));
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
