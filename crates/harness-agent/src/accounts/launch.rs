//! One shared account-launch path for local sessions and the remote server: pick an account,
//! refresh the quota cache when the strategy needs it and wrap the agent command for it.

use std::path::Path;
use std::time::Duration;

use anyhow::anyhow;

use super::{
    Account, AccountBackend, AccountLease, AccountStore, AccountStrategy, AffinityHint, LaunchPlan,
    bound_account, launch_plan, refresh_quota_cache, select_with_hint, session_is_bound,
    validate_name,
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
    let host_store = if cfg!(test) {
        Err(anyhow!("host account store is disabled in unit tests"))
    } else {
        AccountStore::open_default()
    };
    let store = match host_store {
        Ok(store) => store,
        Err(_) if pinned.is_none() => {
            return Ok(PlannedAccountLaunch {
                plan: raw_plan(program, args),
                lease: None,
                account: None,
                strategy: AccountStrategy::default(),
                rebound_from: None,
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
    if matches!(
        strategy,
        AccountStrategy::HighestQuota | AccountStrategy::CacheRobin
    ) && pinned.is_none()
        && !resume_session.is_some_and(|id| session_is_bound(store, id))
        && let Some(family) = AccountBackend::from_preset(backend)
    {
        let max_age = match family {
            AccountBackend::Claude => Duration::from_secs(120),
            AccountBackend::Agy => Duration::from_secs(300),
        };
        refresh_quota_cache(store, family, max_age).await;
    }
    let hint = AffinityHint {
        cwd: cwd.map(Path::to_path_buf),
        model: model.map(str::to_string),
        parent_account: parent_account.map(str::to_string),
    };
    let selection = select_with_hint(
        store,
        backend,
        pinned,
        resume_session,
        strategy,
        &[],
        Some(&hint),
    )?;
    let account = selection.account.as_ref().map(|a| a.name.clone());
    let rebound_from = match (resume_session, account.as_deref()) {
        (Some(id), Some(new)) => bound_account(store, id).filter(|old| old != new),
        _ => None,
    };
    let plan = launch_plan(store, selection.account.as_ref(), program, args).await?;
    Ok(PlannedAccountLaunch {
        plan,
        lease: selection.lease,
        account,
        strategy,
        rebound_from,
    })
}
