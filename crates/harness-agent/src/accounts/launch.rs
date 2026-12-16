//! One shared account-launch path for local sessions and the remote server: pick an account,
//! refresh the quota cache when the strategy needs it and wrap the agent command for it.

use std::path::Path;

use anyhow::anyhow;

use super::usage::load_quota_snapshots;
use super::{
    Account, AccountBackend, AccountLease, AccountStore, AccountStrategy, AffinityHint, LaunchPlan,
    STATE_FILE, State, bound_account, is_account_usable, launch_plan, now_secs,
    refresh_quota_cache, select_with_hint, validate_name,
};
use crate::config::BackendPreset;
use crate::history::HistoryStore;

/// Result of choosing an account for one agent launch.
#[derive(Debug)]
pub struct PlannedAccountLaunch {
    /// Command to spawn (wrapped for the account when one was selected).
    pub plan: LaunchPlan,
    /// Marks the account in use until dropped.
    pub lease: Option<AccountLease>,
    /// Selected account, `None` for an unwrapped host launch.
    pub account: Option<String>,
    pub strategy: AccountStrategy,
    /// Account a resumed session was bound to when routing moved it to another one.
    pub rebound_from: Option<String>,
    /// True when `resume_session` was bound to an account from a different backend family
    /// (e.g. `-r <agy-session> --backend claude`), so the new backend will replay history.
    pub rebound_cross_backend: bool,
}

/// Decides whether `plan_account_launch_with_store` should run a lightweight quota refresh
/// before account selection.
///
/// - Never refreshes when an account is explicitly `pinned` or when the strategy does not use
///   quota snapshots.
/// - For `Failover`: refreshes only when there are at least two enabled accounts in `family`
///   (so failover is possible) and at least one usable account has a missing or stale snapshot
///   (`>= family.quota_max_age()`).
/// - For `HighestQuota` and `CacheRobin`: refreshes whenever unbound, or when an unpinned
///   bound resume has a stale/missing snapshot and an alternative account exists.
pub(super) fn should_refresh_quota_cache(
    store: &AccountStore,
    strategy: AccountStrategy,
    family: AccountBackend,
    pinned: Option<&str>,
    resume_session: Option<&str>,
    now: u64,
) -> bool {
    if !strategy.uses_quota_refresh() || pinned.is_some() {
        return false;
    }
    let (Ok(accounts), Ok(state)) = (store.list(), store.load::<State>(STATE_FILE)) else {
        return false;
    };
    let family_enabled: Vec<&Account> = accounts
        .iter()
        .filter(|a| a.backend == family && a.enabled)
        .collect();
    if family_enabled.is_empty() {
        return false;
    }
    let max_age_secs = family.quota_max_age().as_secs();
    let snapshots = load_quota_snapshots(store);
    let is_stale = |name: &str| {
        snapshots
            .get(name)
            .is_none_or(|s| now.saturating_sub(s.fetched_at) >= max_age_secs)
    };
    let bound_same_family = resume_session
        .and_then(|id| bound_account(store, id))
        .and_then(|name| accounts.iter().find(|a| a.name == name))
        .filter(|a| a.backend == family);

    if let Some(bound) = bound_same_family {
        // Bound resume only benefits from a refresh if an alternative exists and the bound
        // account's quota snapshot is missing or stale.
        return family_enabled.len() >= 2 && is_stale(&bound.name);
    }

    if strategy == AccountStrategy::Failover {
        if family_enabled.len() < 2 {
            return false;
        }
        return family_enabled
            .iter()
            .filter(|a| is_account_usable(a, &state, now, &[]))
            .any(|a| is_stale(&a.name));
    }

    // HighestQuota / CacheRobin: refresh if any usable account in the family is stale/missing.
    family_enabled
        .iter()
        .filter(|a| is_account_usable(a, &state, now, &[]))
        .any(|a| is_stale(&a.name))
}

/// Validates a pinned account without acquiring a lease (for early remote handshake checks).
///
/// Unknown, disabled, wrong-family and malformed names all fail with the same generic,
/// path-free message that never mentions any other account.
pub fn validate_pinned_account(
    store: &AccountStore,
    backend: BackendPreset,
    pinned: &str,
) -> anyhow::Result<Account> {
    let unavailable = || anyhow!("account `{pinned}` is not available for backend {backend}");
    if validate_name(pinned).is_err() {
        // The raw text is not echoed: it is not a valid account name.
        return Err(anyhow!("invalid account name"));
    }
    let family = AccountBackend::from_preset(backend).ok_or_else(unavailable)?;
    let account = store.get(pinned).ok().flatten().ok_or_else(unavailable)?;
    if !account.enabled || account.backend != family {
        return Err(unavailable());
    }
    Ok(account)
}

/// Raw launch of `program` with no account wrapping.
fn raw_plan(program: String, args: Vec<String>) -> LaunchPlan {
    LaunchPlan {
        program: program.clone(),
        args: args.clone(),
        label_program: program,
        label_args: args,
        env_set: Vec::new(),
        env_remove: Vec::new(),
    }
}

/// Account selection + quota refresh + launch plan using the default host store and settings.
///
/// Without a host account store an unpinned launch runs the command unchanged; a pinned account
/// is then an error. Under `cfg!(test)` the host store is never opened.
#[allow(clippy::too_many_arguments)]
pub async fn plan_account_launch(
    backend: BackendPreset,
    model: Option<&str>,
    pinned: Option<&str>,
    resume_session: Option<&str>,
    cwd: Option<&Path>,
    parent_account: Option<&str>,
    program: String,
    args: Vec<String>,
) -> anyhow::Result<PlannedAccountLaunch> {
    // Unit tests must never see the host's real account store: with accounts present, every
    // spawn would be wrapped in `bwrap --unshare-pid` and host routing state would leak in.
    let host_store = AccountStore::open_for_runtime();
    let store = match host_store {
        Ok(store) => store,
        Err(_) if pinned.is_none() => {
            return Ok(PlannedAccountLaunch {
                plan: raw_plan(program, args),
                lease: None,
                account: None,
                strategy: AccountStrategy::default(),
                rebound_from: None,
                rebound_cross_backend: false,
            });
        }
        Err(err) => return Err(err),
    };
    let strategy = crate::settings::load_settings().account_strategy;
    let resume = resume_session.map(|id| {
        HistoryStore::default_store()
            .resolve_session_id(id)
            .unwrap_or_else(|_| id.to_string())
    });
    plan_account_launch_with_store(
        &store,
        strategy,
        backend,
        model,
        pinned,
        resume.as_deref(),
        cwd,
        parent_account,
        program,
        args,
    )
    .await
}

/// Store/strategy-injected variant of [`plan_account_launch`] for the server and tests.
#[allow(clippy::too_many_arguments)]
pub async fn plan_account_launch_with_store(
    store: &AccountStore,
    strategy: AccountStrategy,
    backend: BackendPreset,
    model: Option<&str>,
    pinned: Option<&str>,
    resume_session: Option<&str>,
    cwd: Option<&Path>,
    parent_account: Option<&str>,
    program: String,
    args: Vec<String>,
) -> anyhow::Result<PlannedAccountLaunch> {
    if let Some(family) = AccountBackend::from_preset(backend)
        && should_refresh_quota_cache(store, strategy, family, pinned, resume_session, now_secs())
    {
        refresh_quota_cache(store, family, family.quota_max_age()).await;
    }
    let hint = AffinityHint {
        cwd: cwd.map(Path::to_path_buf),
        model: model.map(str::to_string),
        parent_account: parent_account.map(str::to_string),
    };
    let exclude = super::current_excluded_accounts();
    let selection = select_with_hint(
        store,
        backend,
        pinned,
        resume_session,
        strategy,
        &exclude,
        Some(&hint),
    )?;
    let account = selection.account.as_ref().map(|a| a.name.clone());
    let bound_prev = resume_session.and_then(|id| bound_account(store, id));
    let target_family = AccountBackend::from_preset(backend);
    let rebound_cross_backend = bound_prev
        .as_deref()
        .and_then(|old| store.get(old).ok().flatten())
        .is_some_and(|old_acc| Some(old_acc.backend) != target_family);
    let rebound_from = match (bound_prev, account.as_deref()) {
        (Some(old), Some(new)) if old != new => Some(old),
        (Some(old), None) if rebound_cross_backend => Some(old),
        _ => None,
    };
    let plan = launch_plan(store, selection.account.as_ref(), program, args).await?;
    Ok(PlannedAccountLaunch {
        plan,
        lease: selection.lease,
        account,
        strategy,
        rebound_from,
        rebound_cross_backend,
    })
}
