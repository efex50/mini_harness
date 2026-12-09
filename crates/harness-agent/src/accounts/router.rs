//! Account selection: pinned accounts, sticky session bindings and rotation strategies.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use super::usage::{fresh_quota_scores, windows_at};
use super::{Account, AccountBackend, AccountStore, STATE_FILE, State, now_secs};
use crate::config::BackendPreset;

const MAX_SESSIONS: usize = 2000;

/// Live lease counts keyed by store root and account name.
type InFlight = BTreeMap<(PathBuf, String), usize>;

static IN_FLIGHT: Mutex<InFlight> = Mutex::new(BTreeMap::new());

fn in_flight() -> MutexGuard<'static, InFlight> {
    IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn flight_key(store: &AccountStore, name: &str) -> (PathBuf, String) {
    (store.root().to_path_buf(), name.to_string())
}

/// How an account is chosen when several are eligible.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountStrategy {
    /// First eligible account in registry order.
    #[default]
    Failover,
    /// Fewest in-flight launches, then fewest tokens in the last 5 hours.
    LeastLoaded,
    /// Rotates through eligible accounts.
    RoundRobin,
    /// Most remaining provider quota first (cached snapshot; 5-point buckets), then fewest
    /// in-flight launches, then priority.
    HighestQuota,
}

/// Quota share below which an account is only used when nothing better is known.
const LOW_WATERMARK: f64 = 10.0;
/// Width of one quota bucket in percentage points; avoids flapping between close accounts.
const QUOTA_QUANTUM: f64 = 5.0;

/// Counts one in-flight launch of an account until dropped.
#[derive(Debug)]
pub struct AccountLease {
    key: (PathBuf, String),
}

impl Drop for AccountLease {
    fn drop(&mut self) {
        let mut map = in_flight();
        let remaining = map.get(&self.key).copied().unwrap_or(0);
        if remaining > 1 {
            map.insert(self.key.clone(), remaining - 1);
        } else {
            map.remove(&self.key);
        }
    }
}

/// Availability of an account family based on enabled and non-cooling accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FamilyHealth {
    Ready,
    Cooling { reset_in_secs: u64 },
    Disabled,
}

pub(super) fn is_account_usable(
    account: &Account,
    state: &State,
    now: u64,
    exclude: &[String],
) -> bool {
    account.enabled
        && !exclude.contains(&account.name)
        && state.cooldowns.get(&account.name).is_none_or(|&t| t <= now)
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
        .filter_map(|a| state.cooldowns.get(&a.name).copied())
        .filter(|&t| t > now)
        .min();
    if let Some(reset) = earliest {
        return FamilyHealth::Cooling {
            reset_in_secs: reset.saturating_sub(now),
        };
    }
    FamilyHealth::Disabled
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
            if !account.enabled {
                bail!("session is bound to account `{name}`, which is disabled");
            }
            if account.backend != family {
                bail!(
                    "session is bound to account `{name}` ({}), not a {} account",
                    account.backend.label(),
                    family.label()
                );
            }
            if pinned.is_some_and(|p| p != name) {
                bail!("session is bound to account `{name}`, not the requested account");
            }
            return Ok(take_lease(&mut in_flight(), store, account.clone()));
        }
    }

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
        return Ok(take_lease(&mut in_flight(), store, account.clone()));
    }

    let family_accounts: Vec<&Account> = accounts.iter().filter(|a| a.backend == family).collect();
    if family_accounts.is_empty() {
        return Ok(Selection {
            account: None,
            lease: None,
        });
    }

    let now = now_secs();
    let mut candidates: Vec<&Account> = family_accounts
        .iter()
        .copied()
        .filter(|a| is_account_usable(a, &state, now, exclude))
        .collect();
    // Every strategy follows the human-set order: priority first, then name.
    candidates.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
    if candidates.is_empty() {
        let earliest = family_accounts
            .iter()
            .filter(|a| a.enabled && !exclude.contains(&a.name))
            .filter_map(|a| state.cooldowns.get(&a.name).copied())
            .filter(|&t| t > now)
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

    // Read before taking the in-flight lock so the two locks are never nested.
    let quota_scores = if strategy == AccountStrategy::HighestQuota {
        fresh_quota_scores(store, now)
    } else {
        BTreeMap::new()
    };
    let mut map = in_flight();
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
                let load = map.get(&flight_key(store, &a.name)).copied().unwrap_or(0);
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
                let load = map
                    .get(&flight_key(store, &account.name))
                    .copied()
                    .unwrap_or(0);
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
    };
    Ok(take_lease(&mut map, store, chosen.clone()))
}

/// Records that `account` is now in use by this process.
fn take_lease(map: &mut InFlight, store: &AccountStore, account: Account) -> Selection {
    let key = flight_key(store, &account.name);
    *map.entry(key.clone()).or_insert(0) += 1;
    Selection {
        account: Some(account),
        lease: Some(AccountLease { key }),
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
