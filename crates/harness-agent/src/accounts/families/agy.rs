use std::time::Duration;

use harness_core::error::{FetchFailure, FetchOutcome, SkipReason};
use harness_core::fleet::redact::redact_secrets;

use crate::accounts::family::{
    AccountFamily, AccountFamilySpec, BoxFuture, ConfigMountKind, LoginMode, QuotaGroupSpec,
    QuotaReadResult,
};
use crate::accounts::isolation::{launch_plan, run_isolated_stdout_raw};
use crate::accounts::usage::{
    QuotaBucket, agy_quota_group_for_model, format_agy_unavailable_native, parse_agy_usage_json,
    parse_agy_usage_tsv,
};
use crate::accounts::{Account, AccountBackend, AccountStore};

const QUOTA_GROUPS: &[QuotaGroupSpec] = &[
    QuotaGroupSpec {
        id: "gemini",
        display_title: "agy / gemini",
        sample_model: "gemini-4-hydrogen",
        capacity_factor: 1.0,
    },
    QuotaGroupSpec {
        id: "claude/gpt",
        display_title: "agy / claude/gpt",
        sample_model: "sonnet",
        // AGY's third-party Claude/GPT 5h window has a small absolute capacity
        // compared to Gemini / native Claude / ChatGPT; 0.25 ranks a full
        // `agy/claude/gpt` bucket below big groups with >25% remaining while
        // keeping it usable as overflow.
        capacity_factor: 0.25,
    },
];

const SPEC: AccountFamilySpec = AccountFamilySpec {
    id: "agy",
    cli_program: "agy",
    login_args: &[],
    status_args: &["usage"],
    login_mode: LoginMode::InteractiveReplPoll,
    remote_login_hosts: &["accounts.google.com"],
    isolation: ConfigMountKind::BindOverHostDotdir {
        host_dotdir: ".gemini",
    },
    env_remove: &[
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_CLOUD_PROJECT",
    ],
    quota_max_age: Duration::from_secs(300),
    quota_groups: QUOTA_GROUPS,
    in_band_quota_warnings: true,
    capacity_factor: 1.0,
};

pub(in crate::accounts) struct AgyFamily;

pub(in crate::accounts) static AGY_FAMILY: AgyFamily = AgyFamily;

async fn fetch_agy_usage(
    store: &AccountStore,
    account: &Account,
) -> anyhow::Result<(Vec<QuotaBucket>, String)> {
    let plan = launch_plan(
        store,
        Some(account),
        "agy".to_string(),
        vec!["usage".to_string(), "--json".to_string()],
    )
    .await?;
    let (_, raw) = run_isolated_stdout_raw(&plan).await?;
    let quotas = parse_agy_usage_json(&raw).unwrap_or_else(|| parse_agy_usage_tsv(&raw));
    let human = match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(json) => json["response"].as_str().unwrap_or_default().to_owned(),
        Err(_) => raw,
    };
    Ok((quotas, redact_secrets(&human)))
}

impl AccountFamily for AgyFamily {
    fn kind(&self) -> AccountBackend {
        AccountBackend::Agy
    }

    fn spec(&self) -> &'static AccountFamilySpec {
        &SPEC
    }

    fn quota_group_for_model(&self, model_hint: Option<&str>) -> Option<&'static str> {
        Some(agy_quota_group_for_model(model_hint))
    }

    fn fetch_quota<'a>(
        &'a self,
        store: &'a AccountStore,
        account: &'a Account,
    ) -> BoxFuture<'a, QuotaReadResult> {
        Box::pin(async move {
            if cfg!(test) {
                return QuotaReadResult {
                    outcome: FetchOutcome::Skipped(SkipReason::Test),
                    native: None,
                };
            }
            match fetch_agy_usage(store, account).await {
                Ok((quotas, native)) => QuotaReadResult {
                    outcome: FetchOutcome::Fresh(quotas),
                    native: Some(native),
                },
                Err(err) => QuotaReadResult {
                    outcome: FetchOutcome::Unavailable(FetchFailure::Network),
                    native: Some(format_agy_unavailable_native(&err)),
                },
            }
        })
    }
}
