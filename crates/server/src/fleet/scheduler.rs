//! R8: software deployment jobs, a 5-field cron evaluator (UTC) and the persisted offline queue.
//!
//! Delivery is at-most-once: a run is recorded as delivered *before* it is sent to the worker,
//! so a server crash can never execute the same `(idempotency_key, worker, slot)` twice.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::fleet::proto::{Selector, random_hex_secure};
use crate::fleet::store_util;

pub const MAX_JOBS: usize = 200;
const MAX_RUNS_PER_JOB: usize = 200;
const MAX_DELIVERED: usize = 20_000;
const MAX_COMMAND_BYTES: usize = 16 * 1024;
/// Cron search horizon: covers "29 February" expressions.
const SEARCH_DAYS: u64 = 366 * 5;

// ---------------------------------------------------------------- cron

/// Parsed `minute hour day-of-month month day-of-week` expression, one bit per value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr {
    minute: u64,
    hour: u64,
    dom: u64,
    month: u64,
    dow: u64,
    dom_any: bool,
    dow_any: bool,
}

fn parse_field(field: &str, min: u32, max: u32) -> Result<u64, String> {
    let bad = || format!("invalid cron field `{field}` (allowed {min}-{max})");
    let num = |s: &str| -> Result<u32, String> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        s.parse::<u32>()
            .ok()
            .filter(|v| (min..=max).contains(v))
            .ok_or_else(bad)
    };
    let mut mask = 0u64;
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step: u32 = s.parse().map_err(|_| bad())?;
                if step == 0 {
                    return Err(bad());
                }
                (r, step)
            }
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (num(a)?, num(b)?)
        } else {
            let v = num(range)?;
            // `a/n` without a range is not supported.
            if step != 1 {
                return Err(bad());
            }
            (v, v)
        };
        if lo > hi {
            return Err(bad());
        }
        for v in (lo..=hi).step_by(step as usize) {
            mask |= 1u64 << v;
        }
    }
    Ok(mask)
}

/// `(year, month, day)` for a day count since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

impl CronExpr {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        let [minute, hour, dom, month, dow] = fields.as_slice() else {
            return Err("cron needs 5 fields: minute hour dom month dow".to_string());
        };
        let mut dow_mask = parse_field(dow, 0, 7)?;
        // 7 is an alias for Sunday.
        if dow_mask & (1 << 7) != 0 {
            dow_mask = (dow_mask | 1) & !(1 << 7);
        }
        Ok(Self {
            minute: parse_field(minute, 0, 59)?,
            hour: parse_field(hour, 0, 23)?,
            dom: parse_field(dom, 1, 31)?,
            month: parse_field(month, 1, 12)?,
            dow: dow_mask,
            dom_any: dom.starts_with('*'),
            dow_any: dow.starts_with('*'),
        })
    }

    fn day_matches(&self, days: i64) -> bool {
        let (_, month, day) = civil_from_days(days);
        if self.month & (1 << month) == 0 {
            return false;
        }
        let weekday = (days + 4).rem_euclid(7) as u32; // 1970-01-01 was a Thursday
        let dom = self.dom & (1 << day) != 0;
        let dow = self.dow & (1 << weekday) != 0;
        // Vixie cron: when both day fields are restricted, either one may match.
        if !self.dom_any && !self.dow_any {
            dom || dow
        } else {
            dom && dow
        }
    }

    /// First matching minute strictly after `after` (unix seconds, UTC).
    pub fn next_after(&self, after: u64) -> Option<u64> {
        let start_minute = after / 60 + 1;
        let first_day = start_minute / 1440;
        for day in first_day..first_day + SEARCH_DAYS {
            if !self.day_matches(day as i64) {
                continue;
            }
            let from = if day == first_day {
                start_minute % 1440
            } else {
                0
            };
            for m in from..1440 {
                if self.hour & (1 << (m / 60)) != 0 && self.minute & (1 << (m % 60)) != 0 {
                    return Some((day * 1440 + m) * 60);
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------- job model

/// An approved worker (online or not) with its effective tags.
#[derive(Debug, Clone)]
pub struct KnownWorker {
    pub id: String,
    pub tags: Vec<String>,
}

fn selector_matches(selector: &Selector, w: &KnownWorker) -> bool {
    match selector {
        Selector::All => true,
        Selector::Tag(tag) => w.tags.contains(tag),
        Selector::Id(id) => &w.id == id,
        Selector::Any(items) => items.iter().any(|s| selector_matches(s, w)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackageManager {
    Apt,
    Winget,
    Brew,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackageAction {
    Install,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    Exec {
        command: String,
    },
    Script {
        script: String,
    },
    Package {
        manager: PackageManager,
        action: PackageAction,
        package: String,
        #[serde(default)]
        sha256: Option<String>,
    },
}

impl JobKind {
    /// Validates the job and renders the shell command the worker will run.
    pub fn command(&self) -> Result<String, String> {
        match self {
            Self::Exec { command: text } | Self::Script { script: text } => {
                if text.trim().is_empty() || text.len() > MAX_COMMAND_BYTES {
                    return Err(format!(
                        "command/script must be 1..={MAX_COMMAND_BYTES} bytes"
                    ));
                }
                Ok(text.clone())
            }
            Self::Package {
                manager,
                action,
                package,
                sha256,
            } => {
                // The name is interpolated into a shell command: strict allowlist.
                if package.is_empty()
                    || package.len() > 128
                    || !package.starts_with(|c: char| c.is_ascii_alphanumeric())
                    || !package
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._+-@".contains(c))
                {
                    return Err("invalid package name (use [A-Za-z0-9._+@-])".to_string());
                }
                if let Some(sha) = sha256 {
                    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err("sha256 must be 64 hex characters".to_string());
                    }
                    if (*manager, *action) != (PackageManager::Apt, PackageAction::Install) {
                        return Err("sha256 pinning is only supported for Apt Install".to_string());
                    }
                    let sha = sha.to_ascii_lowercase();
                    return Ok(format!(
                        "d=$(mktemp -d) && cd \"$d\" && apt-get download {package} && \
                         echo \"{sha}  $(ls ./*.deb)\" | sha256sum -c - && \
                         DEBIAN_FRONTEND=noninteractive apt-get install -y ./*.deb"
                    ));
                }
                Ok(match (manager, action) {
                    (PackageManager::Apt, PackageAction::Install) => {
                        format!("DEBIAN_FRONTEND=noninteractive apt-get install -y -- {package}")
                    }
                    (PackageManager::Apt, PackageAction::Remove) => {
                        format!("DEBIAN_FRONTEND=noninteractive apt-get remove -y -- {package}")
                    }
                    (PackageManager::Winget, PackageAction::Install) => format!(
                        "winget install --exact --id {package} --silent \
                         --accept-package-agreements --accept-source-agreements"
                    ),
                    (PackageManager::Winget, PackageAction::Remove) => {
                        format!("winget uninstall --exact --id {package} --silent")
                    }
                    (PackageManager::Brew, PackageAction::Install) => {
                        format!("brew install {package}")
                    }
                    (PackageManager::Brew, PackageAction::Remove) => {
                        format!("brew uninstall {package}")
                    }
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Schedule {
    Once,
    Cron(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentJob {
    #[serde(default)]
    pub id: String,
    pub selector: String,
    pub kind: JobKind,
    pub schedule: Schedule,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub run_if_offline: bool,
    #[serde(default)]
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunRecord {
    pub worker_id: String,
    pub slot: u64,
    pub status: String,
    pub at: u64,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub job: DeploymentJob,
    pub created_at: u64,
    /// Token id of the creator; deliveries stop when that token is no longer active.
    pub created_by: String,
    pub next_run: Option<u64>,
    /// worker id -> cron slot awaiting delivery (`0` for one-off jobs). Missed cron slots
    /// coalesce into the newest one.
    #[serde(default)]
    pub pending: BTreeMap<String, u64>,
    #[serde(default)]
    pub runs: VecDeque<RunRecord>,
}

/// One delivery handed to the caller for execution.
#[derive(Debug, Clone)]
pub struct Delivery {
    pub job_id: String,
    pub worker_id: String,
    pub slot: u64,
    pub command: String,
    pub created_by: String,
}

impl Delivery {
    fn key(idem: &str, worker: &str, slot: u64) -> String {
        format!("{idem}\n{worker}\n{slot}")
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    jobs: BTreeMap<String, JobRecord>,
    delivered: BTreeSet<String>,
    delivered_order: VecDeque<String>,
}

pub struct JobStore {
    path: Option<PathBuf>,
    state: Mutex<State>,
}

impl JobStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let state = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("job store lock poisoned")
    }

    fn persist(&self, state: &State) {
        store_util::save_logged(self.path.as_deref(), state);
    }

    pub fn list(&self) -> Vec<JobRecord> {
        self.lock().jobs.values().cloned().collect()
    }

    /// Creates a job. A job with the same idempotency key is returned unchanged
    /// (`created == false`).
    pub fn create(
        &self,
        mut job: DeploymentJob,
        created_by: &str,
        now: u64,
    ) -> Result<(JobRecord, bool), String> {
        Selector::parse(&job.selector).map_err(|e| e.to_string())?;
        job.kind.command()?;
        if job.expires_at.is_some_and(|e| e <= now) {
            return Err("expires_at is in the past".to_string());
        }
        let next_run = match &job.schedule {
            Schedule::Once => Some(now),
            Schedule::Cron(expr) => Some(
                CronExpr::parse(expr)?
                    .next_after(now)
                    .ok_or("cron expression never matches")?,
            ),
        };
        let id = format!("job_{}", random_hex_secure(8).map_err(|e| e.to_string())?);
        if job.idempotency_key.is_empty() {
            job.idempotency_key = id.clone();
        }
        if job.idempotency_key.len() > 128 || job.idempotency_key.chars().any(char::is_control) {
            return Err("idempotency_key must be at most 128 printable characters".to_string());
        }
        let mut state = self.lock();
        if let Some(existing) = state
            .jobs
            .values()
            .find(|r| r.job.idempotency_key == job.idempotency_key)
        {
            return Ok((existing.clone(), false));
        }
        if state.jobs.len() >= MAX_JOBS {
            return Err(format!("at most {MAX_JOBS} jobs; delete old ones first"));
        }
        job.id = id.clone();
        let record = JobRecord {
            job,
            created_at: now,
            created_by: created_by.to_string(),
            next_run,
            pending: BTreeMap::new(),
            runs: VecDeque::new(),
        };
        state.jobs.insert(id, record.clone());
        self.persist(&state);
        Ok((record, true))
    }

    pub fn delete(&self, id: &str) -> bool {
        let mut state = self.lock();
        let removed = state.jobs.remove(id).is_some();
        if removed {
            self.persist(&state);
        }
        removed
    }

    /// Queues due runs for matching workers and returns the deliveries for online ones.
    pub fn tick(
        &self,
        now: u64,
        known: &[KnownWorker],
        online: &BTreeSet<String>,
    ) -> Vec<Delivery> {
        let mut out = Vec::new();
        let mut changed = false;
        let mut guard = self.lock();
        let State {
            jobs,
            delivered,
            delivered_order,
        } = &mut *guard;
        for record in jobs.values_mut() {
            if record.job.expires_at.is_some_and(|e| e <= now) {
                changed |= !record.pending.is_empty() || record.next_run.is_some();
                record.pending.clear();
                record.next_run = None;
                continue;
            }
            if let Some(due) = record.next_run.filter(|due| *due <= now) {
                changed = true;
                let (slot, next) = match &record.job.schedule {
                    Schedule::Once => (0, None),
                    Schedule::Cron(expr) => (
                        due,
                        CronExpr::parse(expr).ok().and_then(|c| c.next_after(now)),
                    ),
                };
                record.next_run = next;
                if let Ok(selector) = Selector::parse(&record.job.selector) {
                    for w in known.iter().filter(|w| selector_matches(&selector, w)) {
                        if online.contains(&w.id) || record.job.run_if_offline {
                            record.pending.insert(w.id.clone(), slot);
                        }
                    }
                }
            }
            let ready: Vec<(String, u64)> = record
                .pending
                .iter()
                .filter(|(w, _)| online.contains(*w))
                .map(|(w, s)| (w.clone(), *s))
                .collect();
            if ready.is_empty() {
                continue;
            }
            let Ok(command) = record.job.kind.command() else {
                continue;
            };
            for (worker_id, slot) in ready {
                changed = true;
                record.pending.remove(&worker_id);
                let key = Delivery::key(&record.job.idempotency_key, &worker_id, slot);
                if !delivered.insert(key.clone()) {
                    continue;
                }
                delivered_order.push_back(key);
                while delivered_order.len() > MAX_DELIVERED {
                    if let Some(old) = delivered_order.pop_front() {
                        delivered.remove(&old);
                    }
                }
                out.push(Delivery {
                    job_id: record.job.id.clone(),
                    worker_id,
                    slot,
                    command: command.clone(),
                    created_by: record.created_by.clone(),
                });
            }
        }
        if changed {
            self.persist(&guard);
        }
        out
    }

    /// Puts back a delivery that certainly never ran (worker busy).
    pub fn requeue(&self, d: &Delivery) {
        let mut state = self.lock();
        let Some(record) = state.jobs.get_mut(&d.job_id) else {
            return;
        };
        record.pending.entry(d.worker_id.clone()).or_insert(d.slot);
        let key = Delivery::key(&record.job.idempotency_key, &d.worker_id, d.slot);
        state.delivered.remove(&key);
        state.delivered_order.retain(|k| k != &key);
        self.persist(&state);
    }

    pub fn record_run(&self, job_id: &str, run: RunRecord) {
        let mut state = self.lock();
        let Some(record) = state.jobs.get_mut(job_id) else {
            return;
        };
        record.runs.push_back(run);
        while record.runs.len() > MAX_RUNS_PER_JOB {
            record.runs.pop_front();
        }
        self.persist(&state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-01-01 00:00:00 UTC, a Thursday.
    const T0: u64 = 1_767_225_600;

    fn next(expr: &str, after: u64) -> u64 {
        CronExpr::parse(expr).unwrap().next_after(after).unwrap()
    }

    #[test]
    fn cron_fields_and_next_run() {
        assert_eq!(next("* * * * *", T0), T0 + 60);
        assert_eq!(next("*/15 * * * *", T0 + 60), T0 + 900);
        assert_eq!(next("30 2 * * *", T0), T0 + 2 * 3600 + 1800);
        assert_eq!(next("0 9-10 * * *", T0 + 9 * 3600), T0 + 10 * 3600);
        assert_eq!(next("5,45 * * * *", T0 + 5 * 60), T0 + 45 * 60);
        // Monday is 2026-01-05.
        assert_eq!(next("0 0 * * 1", T0), T0 + 4 * 86_400);
        // 7 == 0 == Sunday (2026-01-04).
        assert_eq!(next("0 0 * * 7", T0), T0 + 3 * 86_400);
        // Both day fields restricted: either matches.
        assert_eq!(next("0 0 20 * 1", T0), T0 + 4 * 86_400);
        // 1 February.
        assert_eq!(next("0 0 1 2 *", T0), T0 + 31 * 86_400);
        // Leap day 2028-02-29.
        assert_eq!(next("0 0 29 2 *", T0), 1_835_395_200);
        for bad in [
            "* * * *",
            "60 * * * *",
            "* 24 * * *",
            "*/0 * * * *",
            "5-1 * * * *",
            "a * * * *",
            "1/2 * * * *",
        ] {
            assert!(CronExpr::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(CronExpr::parse("0 0 31 2 *").unwrap().next_after(T0), None);
    }

    fn worker(id: &str, tags: &[&str]) -> KnownWorker {
        KnownWorker {
            id: id.into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    fn job(key: &str, schedule: Schedule, offline: bool) -> DeploymentJob {
        DeploymentJob {
            id: String::new(),
            selector: "tag:web".into(),
            kind: JobKind::Exec {
                command: "true".into(),
            },
            schedule,
            expires_at: Some(T0 + 10_000),
            run_if_offline: offline,
            idempotency_key: key.into(),
        }
    }

    #[test]
    fn offline_queue_persists_delivers_once_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let store = JobStore::open(Some(path.clone())).unwrap();
        let known = [
            worker("a", &["web"]),
            worker("b", &["web"]),
            worker("c", &["db"]),
        ];
        let (rec, created) = store
            .create(job("k1", Schedule::Once, true), "t", T0)
            .unwrap();
        assert!(created);
        let (again, created) = store
            .create(job("k1", Schedule::Once, true), "t", T0)
            .unwrap();
        assert!(!created);
        assert_eq!(again.job.id, rec.job.id);

        let online = BTreeSet::from(["a".to_string()]);
        let d = store.tick(T0, &known, &online);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].worker_id, "a");
        assert!(store.tick(T0 + 1, &known, &online).is_empty());

        // Restart: `b` is still queued and delivered on connect, exactly once.
        let store = JobStore::open(Some(path)).unwrap();
        let both = BTreeSet::from(["a".to_string(), "b".to_string()]);
        let d = store.tick(T0 + 100, &known, &both);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].worker_id, "b");
        store.requeue(&d[0]);
        assert_eq!(store.tick(T0 + 101, &known, &both).len(), 1);
        assert!(store.tick(T0 + 102, &known, &both).is_empty());

        // Deleting and re-creating with the same key does not re-run.
        assert!(store.delete(&rec.job.id));
        store
            .create(job("k1", Schedule::Once, true), "t", T0)
            .unwrap();
        assert!(store.tick(T0 + 103, &known, &both).is_empty());

        // Expired queue entries are dropped; without run_if_offline nothing is queued.
        store
            .create(job("k2", Schedule::Once, true), "t", T0)
            .unwrap();
        store
            .create(job("k3", Schedule::Once, false), "t", T0)
            .unwrap();
        assert!(store.tick(T0, &known, &BTreeSet::new()).is_empty());
        assert!(store.tick(T0 + 20_000, &known, &both).is_empty());
    }

    #[test]
    fn cron_job_runs_each_slot() {
        let store = JobStore::open(None).unwrap();
        let known = [worker("a", &["web"])];
        let online = BTreeSet::from(["a".to_string()]);
        store
            .create(
                job("c", Schedule::Cron("*/5 * * * *".into()), false),
                "t",
                T0,
            )
            .unwrap();
        assert!(store.tick(T0 + 10, &known, &online).is_empty());
        assert_eq!(store.tick(T0 + 300, &known, &online).len(), 1);
        assert!(store.tick(T0 + 301, &known, &online).is_empty());
        assert_eq!(store.tick(T0 + 600, &known, &online).len(), 1);
    }

    #[test]
    fn package_commands_are_validated() {
        let pkg = |manager, action, package: &str, sha256: Option<String>| {
            JobKind::Package {
                manager,
                action,
                package: package.into(),
                sha256,
            }
            .command()
        };
        use PackageAction::*;
        use PackageManager::*;
        assert!(
            pkg(Apt, Install, "nginx", None)
                .unwrap()
                .ends_with("-- nginx")
        );
        assert!(
            pkg(Winget, Remove, "Git.Git", None)
                .unwrap()
                .contains("uninstall")
        );
        assert!(pkg(Brew, Install, "a; rm -rf /", None).is_err());
        assert!(pkg(Apt, Install, "-o", None).is_err());
        assert!(pkg(Brew, Install, "jq", Some("a".repeat(64))).is_err());
        assert!(
            pkg(Apt, Install, "jq", Some("a".repeat(64)))
                .unwrap()
                .contains("sha256sum -c")
        );
    }
}
