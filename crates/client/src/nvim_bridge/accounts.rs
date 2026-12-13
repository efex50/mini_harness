//! Account data for the model picker and the per-tab account choice.
//!
//! The bridge only *selects* accounts; it never changes profiles. Payloads carry names, flags,
//! priorities, a tag badge and quota percentages, never credentials, paths or e-mail addresses.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use super::*;
use harness_agent::accounts::{
    AccountBackend, AccountStore, QuotaSnapshot, quota_score, refresh_quota_cache, validate_name,
};
use serde::Serialize;

const AUTO: &str = "auto";
const MAX_QUOTA_BYTES: u64 = 1024 * 1024;
const MAX_HINT_BUCKETS: usize = 4;
const MAX_LABEL_CHARS: usize = 32;
/// Older snapshots are still shown, marked as stale.
const STALE_QUOTA_SECS: u64 = 30 * 60;
const REFRESH_MAX_AGE: Duration = Duration::from_secs(30);
const PICKER_BACKENDS: [BackendPreset; 4] = [
    BackendPreset::Agy,
    BackendPreset::Claude,
    BackendPreset::OpenCode,
    BackendPreset::Codex,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PickerAccount {
    pub(super) name: String,
    pub(super) enabled: bool,
    pub(super) priority: i32,
    pub(super) badge: Option<String>,
    pub(super) quota_hint: Option<String>,
    pub(super) exhausted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PickerGroup {
    pub(super) backend: String,
    pub(super) label: String,
    pub(super) focusable: bool,
    pub(super) selected_account: String,
    /// The router has no side-effect free preview, so this is currently always `None`.
    pub(super) auto_target: Option<String>,
    pub(super) accounts: Vec<PickerAccount>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AccountChoice {
    #[default]
    Auto,
    Named(String),
}

impl AccountChoice {
    pub(super) fn parse(raw: &str) -> Self {
        if raw == AUTO {
            Self::Auto
        } else {
            Self::Named(raw.to_string())
        }
    }

    pub(super) fn label(&self) -> &str {
        match self {
            Self::Auto => AUTO,
            Self::Named(name) => name,
        }
    }
}

/// Account family of a backend id such as `claude`; `None` when accounts do not apply.
pub(super) fn account_family(backend: &str) -> Option<AccountBackend> {
    parse_backend_name(backend)
        .ok()
        .and_then(AccountBackend::from_preset)
}

/// `HarnessConfig::account` for a launch of `backend`; `None` lets the router choose.
pub(super) fn resolve_account(
    overrides: &HashMap<String, AccountChoice>,
    backend: BackendPreset,
) -> Option<String> {
    let family = AccountBackend::from_preset(backend)?;
    match overrides.get(family.label())? {
        AccountChoice::Auto => None,
        AccountChoice::Named(name) => Some(name.clone()),
    }
}

/// Fails unless `name` is an enabled account of `family`. Messages carry no paths.
pub(super) fn check_account(
    store: Option<&AccountStore>,
    family: AccountBackend,
    name: &str,
) -> Result<(), String> {
    validate_name(name).map_err(|_| "invalid account name".to_string())?;
    let store = store.ok_or("the account store is unavailable")?;
    let account = store
        .get(name)
        .map_err(|_| "cannot read the account registry".to_string())?
        .ok_or_else(|| format!("unknown account `{name}`"))?;
    if account.backend != family {
        return Err(format!(
            "account `{name}` is not a {} account",
            family.label()
        ));
    }
    if !account.enabled {
        return Err(format!("account `{name}` is disabled"));
    }
    Ok(())
}

fn clean_label(raw: &str) -> String {
    redact_secrets(raw)
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_LABEL_CHARS)
        .collect()
}

/// `5h 42% · 7d 13%`: the share still available per bucket.
fn quota_hint(snapshot: &QuotaSnapshot, now: u64) -> Option<String> {
    let parts: Vec<String> = snapshot
        .buckets
        .iter()
        .filter(|b| b.detail.is_none())
        .filter_map(|b| {
            let label = clean_label(&b.label);
            if b.disabled {
                return Some(format!("{label} off"));
            }
            let pct = b.remaining_pct.filter(|p| p.is_finite())?;
            Some(format!("{label} {:.0}%", pct.clamp(0.0, 100.0)))
        })
        .take(MAX_HINT_BUCKETS)
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut hint = parts.join(" · ");
    if now.saturating_sub(snapshot.fetched_at) > STALE_QUOTA_SECS {
        hint.push_str(" (stale)");
    }
    Some(hint)
}

/// The percentages-only quota cache. Anything unreadable counts as no data.
fn read_quota_cache(store: &AccountStore) -> BTreeMap<String, QuotaSnapshot> {
    let path = store.root().join("quota.json");
    let readable = std::fs::symlink_metadata(&path)
        .is_ok_and(|m| m.file_type().is_file() && m.len() <= MAX_QUOTA_BYTES);
    if !readable {
        return BTreeMap::new();
    }
    std::fs::read(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

/// Accounts of one family from local files only; never touches the network.
pub(super) fn picker_accounts(
    store: Option<&AccountStore>,
    family: AccountBackend,
) -> Vec<PickerAccount> {
    let Some(store) = store else {
        return Vec::new();
    };
    let Ok(summaries) = store.summaries() else {
        return Vec::new();
    };
    let quotas = read_quota_cache(store);
    let now = now_secs();
    let mut rows: Vec<PickerAccount> = summaries
        .into_iter()
        .filter(|a| a.backend == family)
        .map(|a| {
            let snapshot = quotas.get(&a.name);
            let drained = snapshot
                .and_then(|s| quota_score(&s.buckets, None))
                .is_some_and(|score| score <= 0.0);
            PickerAccount {
                enabled: a.enabled,
                priority: a.priority,
                badge: a.tags.iter().next().map(|t| clean_label(t)),
                quota_hint: snapshot.and_then(|s| quota_hint(s, now)),
                exhausted: a.cooldown_until.is_some() || drained,
                name: a.name,
            }
        })
        .collect();
    rows.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
    rows
}

impl UiActor {
    /// `None` under test unless a directory was given, so tests never read real accounts.
    pub(super) fn account_store(&self) -> Option<AccountStore> {
        if let Some(dir) = &self.cfg.accounts_dir {
            return Some(AccountStore::open(dir.clone()));
        }
        if cfg!(test) {
            return None;
        }
        AccountStore::open_default().ok()
    }

    pub(super) fn picker_groups(&self, id: &str) -> Vec<PickerGroup> {
        let Some(tab) = self.state.tabs.get(id) else {
            return Vec::new();
        };
        let store = self.account_store();
        PICKER_BACKENDS
            .into_iter()
            .filter_map(crate::backends::provider_for)
            .map(|provider| {
                let family = account_family(provider.id());
                let selected = family
                    .and_then(|f| tab.account_override.get(f.label()))
                    .map_or(AUTO, AccountChoice::label);
                PickerGroup {
                    backend: provider.id().to_string(),
                    label: provider.display_name().to_string(),
                    focusable: true,
                    selected_account: selected.to_string(),
                    auto_target: None,
                    accounts: family.map_or_else(Vec::new, |f| picker_accounts(store.as_ref(), f)),
                }
            })
            .collect()
    }

    /// `accounts/usage`: refreshes quota off the actor. The response for `request` is sent
    /// when the refresh has finished.
    pub(super) fn accounts_usage(
        &mut self,
        params: &Value,
        request: Option<Value>,
    ) -> Result<(), RpcError> {
        let family = account_family(req_str(params, "backend")?)
            .ok_or_else(|| invalid_params("that backend has no accounts"))?;
        let store = self.account_store();
        let inbound = self.inbound.clone();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let accounts = match store {
                Some(store) => {
                    // harness-agent's own test guard does not apply to this crate's tests.
                    if !cfg!(test) {
                        refresh_quota_cache(&store, family, REFRESH_MAX_AGE).await;
                    }
                    tokio::task::spawn_blocking(move || picker_accounts(Some(&store), family))
                        .await
                        .unwrap_or_default()
                }
                None => Vec::new(),
            };
            let event = Event::AccountsUsage { request, accounts };
            let _ = inbound.send(Inbound::event(event)).await;
        }));
        Ok(())
    }

    /// `ui/pick_result`. `kind` is `model` (default), `account` or `cancel`.
    pub(super) fn pick_result(&mut self, id: &str, params: &Value) -> Result<Value, RpcError> {
        let pick_id = u64_param(params, &["pick_id", "picker_id"])
            .ok_or_else(|| invalid_params("missing `pick_id`"))?;
        let kind = opt_str(params, "kind")?.unwrap_or("model");
        match kind {
            "model" | "cancel" => {}
            "account" => {
                let result = self.pick_account(id, pick_id, params);
                return self.report_pick(id, result);
            }
            _ => return Err(invalid_params("`kind` must be model, account or cancel")),
        }
        let cancelled =
            kind == "cancel" || params.get("cancelled").and_then(Value::as_bool) == Some(true);
        let value = match opt_str(params, "value")? {
            Some(v) => Some(v),
            None => opt_str(params, "selected")?,
        }
        .filter(|_| !cancelled)
        .map(str::to_string);
        if let Some(tab) = self.state.tabs.get_mut(id)
            && tab.session_pick == Some(pick_id)
        {
            tab.session_pick = None;
            tab.pick = None;
            if let Some(session) = value
                && let Err(err) = self.resume_in_tab(id, &session)
            {
                self.tab_notice(id, NoticeLevel::Error, err);
            }
            return Ok(json!({"ok": true}));
        }
        if let Some(account) = opt_str(params, "account")?
            && let Some(value) = value.as_deref()
        {
            let result = self.pick_model_account(id, pick_id, params, value, account);
            return self.report_pick(id, result);
        }
        self.close_pick(id, pick_id, value);
        Ok(json!({"ok": true}))
    }

    fn report_pick(
        &mut self,
        id: &str,
        result: Result<Value, RpcError>,
    ) -> Result<Value, RpcError> {
        if let Err((_, message)) = &result {
            self.tab_notice(id, NoticeLevel::Error, message.clone());
        }
        result
    }

    /// Hands the picker's outcome to the REPL core.
    fn close_pick(&mut self, id: &str, pick_id: u64, value: Option<String>) {
        if let Some(tab) = self.state.tabs.get_mut(id)
            && tab.pick == Some(pick_id)
        {
            tab.pick = None;
        }
        self.feed(
            id,
            CoreInput::Cmd(ReplCommand::PickResult { pick_id, value }),
        );
    }

    fn require_open_pick(&self, id: &str, pick_id: u64) -> Result<&TabState, RpcError> {
        self.state
            .tabs
            .get(id)
            .filter(|tab| tab.pick == Some(pick_id))
            .ok_or_else(|| invalid_params("that picker is no longer open"))
    }

    /// Validates an account choice for `backend` without changing anything.
    fn check_choice(
        &self,
        id: &str,
        backend: &str,
        account: &str,
    ) -> Result<(BackendPreset, Option<AccountBackend>, AccountChoice), RpcError> {
        let preset = parse_backend_name(backend).map_err(|_| invalid_params("unknown backend"))?;
        let family = AccountBackend::from_preset(preset);
        let choice = AccountChoice::parse(account);
        if let AccountChoice::Named(name) = &choice {
            let family =
                family.ok_or_else(|| invalid_params("that backend does not support accounts"))?;
            let remote = self
                .state
                .tabs
                .get(id)
                .is_some_and(|t| t.server().is_some());
            if remote {
                return Err((
                    ERR_DENIED,
                    "accounts are not supported for remote sessions".into(),
                ));
            }
            check_account(self.account_store().as_ref(), family, name).map_err(invalid_params)?;
        }
        Ok((preset, family, choice))
    }

    fn require_idle(tab: &TabState) -> Result<(), RpcError> {
        if tab.core.state() == CoreState::Idle {
            Ok(())
        } else {
            Err((
                ERR_INVALID_REQUEST,
                "a turn is running; wait for it or cancel it first".into(),
            ))
        }
    }

    fn pick_account(&mut self, id: &str, pick_id: u64, params: &Value) -> Result<Value, RpcError> {
        let backend = req_str(params, "backend")?;
        let account = req_str(params, "account")?;
        let tab = self.require_open_pick(id, pick_id)?;
        let (_, family, choice) = self.check_choice(id, backend, account)?;
        let current = parse_backend_name(&tab.info.backend).ok();
        let switch = family.is_some_and(|family| {
            account_family(&tab.info.backend) == Some(family)
                && tab
                    .account_override
                    .get(family.label())
                    .cloned()
                    .unwrap_or_default()
                    != choice
        });
        if switch {
            Self::require_idle(tab)?;
        }
        let (model, reasoning) = (tab.info.model.clone(), tab.info.reasoning.clone());
        let connected = tab.spec.is_some();
        self.set_choice(id, family, choice.clone());
        self.close_pick(id, pick_id, None);
        let notice = format!("account for {backend}: {}", choice.label());
        match current {
            Some(preset) if switch && connected => {
                self.switch_tab_backend(id, preset, model, reasoning, notice);
            }
            _ => {
                self.tab_notice(id, NoticeLevel::Info, notice);
                self.emit_tab_status(id);
            }
        }
        Ok(json!({"ok": true}))
    }

    /// A model pick that also names the account of its backend.
    fn pick_model_account(
        &mut self,
        id: &str,
        pick_id: u64,
        params: &Value,
        value: &str,
        account: &str,
    ) -> Result<Value, RpcError> {
        let (prefix, model, reasoning) =
            parse_model_slash_args_with_backend(value).map_err(invalid_params)?;
        let tab = self.require_open_pick(id, pick_id)?;
        let backend = match (opt_str(params, "backend")?, prefix.as_deref()) {
            (Some(a), Some(b)) if parse_backend_name(a).ok() != parse_backend_name(b).ok() => {
                return Err(invalid_params("`backend` does not match the picked model"));
            }
            (Some(a), _) => a.to_string(),
            (None, Some(b)) => b.to_string(),
            (None, None) => tab.info.backend.clone(),
        };
        let (preset, family, choice) = self.check_choice(id, &backend, account)?;
        let same_backend = parse_backend_name(&tab.info.backend).ok() == Some(preset);
        let changed = family.is_some_and(|f| {
            tab.account_override
                .get(f.label())
                .cloned()
                .unwrap_or_default()
                != choice
        });
        let switch = !same_backend || changed;
        if switch {
            Self::require_idle(tab)?;
        }
        self.set_choice(id, family, choice.clone());
        if switch {
            self.close_pick(id, pick_id, None);
            let notice = format!(
                "switching to {preset} ({model}), account {}...",
                choice.label()
            );
            self.switch_tab_backend(id, preset, Some(model), reasoning, notice);
        } else {
            self.close_pick(id, pick_id, Some(value.to_string()));
        }
        Ok(json!({"ok": true}))
    }

    fn set_choice(&mut self, id: &str, family: Option<AccountBackend>, choice: AccountChoice) {
        if let Some(family) = family
            && let Some(tab) = self.state.tabs.get_mut(id)
        {
            tab.account_override
                .insert(family.label().to_string(), choice);
        }
    }
}
