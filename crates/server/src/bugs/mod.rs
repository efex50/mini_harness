//! Automatic Bug Report -> GitHub Issue -> Auto-Fix loop core types, configuration,
//! GitHub repository validation, and per-reporter / global token-bucket rate limiting.
//!
//! Security contract (`AGENTS.md` §3):
//! - Safe defaults: `enabled = false`, `auto_fix = false`, `auto_deploy = false`.
//! - Secrets are scrubbed via `harness_core::fleet::redact::redact_secrets` before persistence,
//!   GitHub export, prompt rendering, or Telegram display.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod autofix;
pub mod github;
pub mod judge;
pub mod policy;
pub mod store;

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;

use anyhow::bail;
use serde::{Deserialize, Serialize};

use crate::fleet::store_util::now_unix;

pub use autofix::{ActiveFix, AutoFixCoordinator, AutoFixPrompt, DiffVerification};
pub use github::{
    FakeGhRunner, GH_TIMEOUT, GhOutput, GhRunner, RealGhRunner, close_issue, format_issue_body,
    parse_issue_url, post_comment, sanitize_home_paths, sync_pending_bug,
};
pub use policy::{
    AUTOFIX_COOLDOWN_SECS, MAX_AUTOFIX_ATTEMPTS, is_eligible_for_autofix, is_protected_component,
    touches_protected_path,
};
pub use store::{
    BUGS_DB_FILE_NAME, BugListFilter, BugStore, MAX_COMPONENT_BYTES, MAX_EXCERPT_BYTES,
    MAX_REPORTER_BYTES, MAX_REPRO_BYTES, MAX_TITLE_BYTES, ReportResult, compute_fingerprint,
};

/// Default per-reporter bug report cap per hour.
pub const DEFAULT_REPORTER_RATE_LIMIT: u64 = 10;
/// Default global bug report cap per hour across all reporters.
pub const DEFAULT_GLOBAL_RATE_LIMIT: u64 = 60;
/// Rate-limit refill window (1 hour in seconds).
pub const RATE_LIMIT_WINDOW_SECS: u64 = 3600;
/// Upper bound on distinct reporter buckets retained in memory.
const MAX_TRACKED_REPORTERS: usize = 1024;
/// Maximum length of a GitHub owner or repository segment.
const MAX_GH_SEGMENT_LEN: usize = 100;

/// Classification of a reported issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BugKind {
    Bug,
    Limitation,
}

impl BugKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Limitation => "limitation",
        }
    }
}

impl fmt::Display for BugKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BugKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bug" => Ok(Self::Bug),
            "limitation" => Ok(Self::Limitation),
            other => bail!("invalid bug kind: {other}"),
        }
    }
}

/// Impact level of a reported bug.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Low,
    #[default]
    Medium,
    High,
    Critical,
}

impl Severity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Severity {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "critical" => Ok(Self::Critical),
            other => bail!("invalid severity: {other}"),
        }
    }
}

/// Lifecycle state of a tracked bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BugStatus {
    Open,
    Fixing,
    Fixed,
    Wontfix,
    NeedsHuman,
}

impl BugStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Fixing => "fixing",
            Self::Fixed => "fixed",
            Self::Wontfix => "wontfix",
            Self::NeedsHuman => "needs_human",
        }
    }
}

impl fmt::Display for BugStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BugStatus {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "open" => Ok(Self::Open),
            "fixing" => Ok(Self::Fixing),
            "fixed" => Ok(Self::Fixed),
            "wontfix" => Ok(Self::Wontfix),
            "needs_human" => Ok(Self::NeedsHuman),
            other => bail!("invalid bug status: {other}"),
        }
    }
}

/// GitHub issue synchronization status for a bug record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GhSync {
    Pending,
    Done,
    Failed,
    Disabled,
}

impl GhSync {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Disabled => "disabled",
        }
    }
}

impl fmt::Display for GhSync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GhSync {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            "disabled" => Ok(Self::Disabled),
            other => bail!("invalid gh_sync status: {other}"),
        }
    }
}

/// Who wrote the text of a bug record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BugOrigin {
    Main,
    /// Raw text from a worker agent: may hold private user data, so it is never synced to GitHub
    /// or fixed automatically.
    Agent,
}

impl BugOrigin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Agent => "agent",
        }
    }
}

impl FromStr for BugOrigin {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "main" => Ok(Self::Main),
            "agent" => Ok(Self::Agent),
            other => bail!("invalid bug origin: {other}"),
        }
    }
}

/// State of the background classification of a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Triage {
    Pending,
    Done,
    Failed,
    Skipped,
}

impl Triage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

impl FromStr for Triage {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            other => bail!("invalid triage state: {other}"),
        }
    }
}

/// Untrusted input payload supplied when reporting a bug or limitation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BugReportInput {
    pub kind: BugKind,
    #[serde(default)]
    pub severity: Severity,
    pub title: String,
    pub component: String,
    #[serde(default)]
    pub repro: String,
    #[serde(default)]
    pub error_excerpt: String,
}

/// Persisted bug record stored in `<data>/bugs.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bug {
    pub id: String,
    pub fingerprint: String,
    pub kind: BugKind,
    pub severity: Severity,
    pub status: BugStatus,
    pub title: String,
    pub component: String,
    pub repro: String,
    pub error_excerpt: String,
    pub reporter: String,
    pub occurrences: u64,
    pub attempts: u32,
    pub last_attempt_at: Option<u64>,
    pub last_seen_at: u64,
    pub gh_sync: GhSync,
    pub gh_issue_number: Option<u64>,
    pub gh_issue_url: Option<String>,
    pub fix_handoff_id: Option<String>,
    pub closed_reason: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub origin: BugOrigin,
    pub triage: Triage,
    pub triage_attempts: u32,
    pub duplicate_of: Option<String>,
    /// Title as first reported (sanitized); never rewritten by triage.
    pub raw_title: String,
    /// Detail as first reported (sanitized); never rewritten by triage.
    pub raw_detail: String,
}

/// Append-only audit trail entry associated with a [`Bug`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BugEvent {
    pub id: i64,
    pub bug_id: String,
    pub event_type: String,
    pub actor: String,
    pub detail: String,
    pub created_at: u64,
}

/// Operator configuration for the bug-tracking and auto-fix subsystem (`[bugs]` in `serve.toml`).
///
/// All dangerous actions default to `false` (fail-closed).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BugsConfig {
    pub enabled: bool,
    pub github_repo: Option<String>,
    pub auto_fix: bool,
    pub auto_deploy: bool,
}

impl BugsConfig {
    /// Validates operator configuration fields (notably `github_repo` if present).
    pub fn validate(&self) -> anyhow::Result<()> {
        if let Some(repo) = self.github_repo.as_deref()
            && !validate_github_repo(repo)
        {
            bail!("invalid bugs.github_repo `{repo}` (expected owner/repo)");
        }
        Ok(())
    }
}

/// Validates a GitHub `owner/repo` slug strictly matching `^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$`,
/// rejecting leading `.`/`-` in either segment and rejecting `..` anywhere.
pub fn validate_github_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    if name.contains('/') {
        return false;
    }
    valid_gh_segment(owner) && valid_gh_segment(name)
}

fn valid_gh_segment(seg: &str) -> bool {
    if seg.is_empty() || seg.len() > MAX_GH_SEGMENT_LEN {
        return false;
    }
    if seg.starts_with('.') || seg.starts_with('-') {
        return false;
    }
    if seg.contains("..") {
        return false;
    }
    seg.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Reason a bug report submission was rejected by [`BugRateLimiter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitRejection {
    ReporterLimitExceeded,
    GlobalLimitExceeded,
}

impl fmt::Display for RateLimitRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReporterLimitExceeded => {
                f.write_str("per-reporter bug report rate limit exceeded (10/hour)")
            }
            Self::GlobalLimitExceeded => {
                f.write_str("global bug report rate limit exceeded (60/hour)")
            }
        }
    }
}

impl std::error::Error for RateLimitRejection {}

/// Exact integer token bucket: 1 token == `window_secs` units, refilling at `capacity` units/sec.
#[derive(Debug, Clone)]
struct TokenBucket {
    capacity: u64,
    window_secs: u64,
    units: u64,
    last_refill_secs: u64,
}

impl TokenBucket {
    fn new(capacity: u64, window_secs: u64, now_secs: u64) -> Self {
        let cap = capacity.max(1);
        let win = window_secs.max(1);
        Self {
            capacity: cap,
            window_secs: win,
            units: cap.saturating_mul(win),
            last_refill_secs: now_secs,
        }
    }

    fn max_units(&self) -> u64 {
        self.capacity.saturating_mul(self.window_secs)
    }

    fn refill(&mut self, now_secs: u64) {
        if now_secs > self.last_refill_secs {
            let elapsed = now_secs - self.last_refill_secs;
            let added = elapsed.saturating_mul(self.capacity);
            self.units = self.units.saturating_add(added).min(self.max_units());
            self.last_refill_secs = now_secs;
        }
    }

    fn has_token(&self) -> bool {
        self.units >= self.window_secs
    }

    fn is_full(&self) -> bool {
        self.units >= self.max_units()
    }

    fn consume_one(&mut self) {
        self.units = self.units.saturating_sub(self.window_secs);
    }
}

struct LimiterState {
    global: TokenBucket,
    reporters: HashMap<String, TokenBucket>,
}

/// Per-reporter (`10/h`) and global (`60/h`) token-bucket rate limiter for `bug_report`.
pub struct BugRateLimiter {
    per_reporter_limit: u64,
    window_secs: u64,
    state: Mutex<LimiterState>,
}

impl Default for BugRateLimiter {
    fn default() -> Self {
        Self::new(
            DEFAULT_REPORTER_RATE_LIMIT,
            DEFAULT_GLOBAL_RATE_LIMIT,
            RATE_LIMIT_WINDOW_SECS,
        )
    }
}

impl BugRateLimiter {
    /// Creates a rate limiter with custom capacities and window duration (in seconds).
    pub fn new(per_reporter_limit: u64, global_limit: u64, window_secs: u64) -> Self {
        Self::new_at(per_reporter_limit, global_limit, window_secs, now_unix())
    }

    /// Creates a rate limiter anchored at an explicit timestamp (useful for deterministic tests).
    pub fn new_at(
        per_reporter_limit: u64,
        global_limit: u64,
        window_secs: u64,
        now_secs: u64,
    ) -> Self {
        let win = window_secs.max(1);
        Self {
            per_reporter_limit: per_reporter_limit.max(1),
            window_secs: win,
            state: Mutex::new(LimiterState {
                global: TokenBucket::new(global_limit, win, now_secs),
                reporters: HashMap::new(),
            }),
        }
    }

    /// Attempts to consume one report token for `reporter` at the current wall-clock time.
    pub fn check_and_take(&self, reporter: &str) -> Result<(), RateLimitRejection> {
        self.check_and_take_at(reporter, now_unix())
    }

    /// Attempts to consume one report token for `reporter` at `now_secs`.
    ///
    /// Both the per-reporter and global buckets are checked before deducting from either, so a
    /// rejected call never consumes tokens from the other bucket.
    pub fn check_and_take_at(
        &self,
        reporter: &str,
        now_secs: u64,
    ) -> Result<(), RateLimitRejection> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        state.global.refill(now_secs);
        if !state.global.has_token() {
            return Err(RateLimitRejection::GlobalLimitExceeded);
        }

        if !state.reporters.contains_key(reporter) && state.reporters.len() >= MAX_TRACKED_REPORTERS
        {
            for bucket in state.reporters.values_mut() {
                bucket.refill(now_secs);
            }
            state.reporters.retain(|_, b| !b.is_full());
            if state.reporters.len() >= MAX_TRACKED_REPORTERS
                && let Some(oldest_key) = state
                    .reporters
                    .iter()
                    .min_by_key(|(_, b)| b.last_refill_secs)
                    .map(|(k, _)| k.clone())
            {
                state.reporters.remove(&oldest_key);
            }
        }

        let per_limit = self.per_reporter_limit;
        let win = self.window_secs;
        let bucket = state
            .reporters
            .entry(reporter.to_string())
            .or_insert_with(|| TokenBucket::new(per_limit, win, now_secs));
        bucket.refill(now_secs);
        if !bucket.has_token() {
            return Err(RateLimitRejection::ReporterLimitExceeded);
        }

        bucket.consume_one();
        state.global.consume_one();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_are_fail_closed() {
        let cfg = BugsConfig::default();
        assert!(!cfg.enabled);
        assert!(cfg.github_repo.is_none());
        assert!(!cfg.auto_fix);
        assert!(!cfg.auto_deploy);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validate_github_repo_strict() {
        for good in [
            "owner/repo",
            "Org-1/mini_harness",
            "a/b",
            "alice_01/foo.bar-baz",
            "123/456",
        ] {
            assert!(validate_github_repo(good), "expected valid: {good}");
        }
        for bad in [
            "",
            "owner",
            "/repo",
            "owner/",
            "owner/repo/extra",
            ".owner/repo",
            "-owner/repo",
            "owner/.repo",
            "owner/-repo",
            "owner/re..po",
            "ow..ner/repo",
            "owner/repo --evil",
            "owner/repo\n",
            "https://github.com/owner/repo",
            "owner/repo?x=1",
        ] {
            assert!(!validate_github_repo(bad), "expected invalid: {bad}");
        }
    }

    #[test]
    fn enum_roundtrips() {
        for k in [BugKind::Bug, BugKind::Limitation] {
            assert_eq!(BugKind::from_str(k.as_str()).unwrap(), k);
        }
        for s in [
            Severity::Low,
            Severity::Medium,
            Severity::High,
            Severity::Critical,
        ] {
            assert_eq!(Severity::from_str(s.as_str()).unwrap(), s);
        }
        for st in [
            BugStatus::Open,
            BugStatus::Fixing,
            BugStatus::Fixed,
            BugStatus::Wontfix,
            BugStatus::NeedsHuman,
        ] {
            assert_eq!(BugStatus::from_str(st.as_str()).unwrap(), st);
        }
        for g in [
            GhSync::Pending,
            GhSync::Done,
            GhSync::Failed,
            GhSync::Disabled,
        ] {
            assert_eq!(GhSync::from_str(g.as_str()).unwrap(), g);
        }
    }

    #[test]
    fn rate_limiter_enforces_per_reporter_and_refills() {
        let limiter = BugRateLimiter::new_at(10, 60, 3600, 1000);
        for _ in 0..10 {
            assert_eq!(limiter.check_and_take_at("agent-a", 1000), Ok(()));
        }
        assert_eq!(
            limiter.check_and_take_at("agent-a", 1000),
            Err(RateLimitRejection::ReporterLimitExceeded)
        );
        // Another reporter is still allowed.
        assert_eq!(limiter.check_and_take_at("agent-b", 1000), Ok(()));
        // After 360s (1/10th hour), 1 token refills for agent-a.
        assert_eq!(limiter.check_and_take_at("agent-a", 1360), Ok(()));
        assert_eq!(
            limiter.check_and_take_at("agent-a", 1360),
            Err(RateLimitRejection::ReporterLimitExceeded)
        );
    }

    #[test]
    fn rate_limiter_enforces_global_limit_without_burning_on_reporter_reject() {
        let limiter = BugRateLimiter::new_at(10, 60, 3600, 0);
        // Exhaust global bucket using 6 distinct reporters * 10 reports each = 60.
        for r in 0..6 {
            let name = format!("rep-{r}");
            for _ in 0..10 {
                assert_eq!(limiter.check_and_take_at(&name, 0), Ok(()));
            }
            // Extra rejected calls on rep-0..rep-4 must not burn global tokens needed by later reporters.
            if r < 5 {
                assert_eq!(
                    limiter.check_and_take_at(&name, 0),
                    Err(RateLimitRejection::ReporterLimitExceeded)
                );
            }
        }
        // 7th reporter hits global limit.
        assert_eq!(
            limiter.check_and_take_at("rep-6", 0),
            Err(RateLimitRejection::GlobalLimitExceeded)
        );
        // After 60 seconds (1/60th hour), 1 global token refills.
        assert_eq!(limiter.check_and_take_at("rep-6", 60), Ok(()));
        assert_eq!(
            limiter.check_and_take_at("rep-6", 60),
            Err(RateLimitRejection::GlobalLimitExceeded)
        );
    }
}
