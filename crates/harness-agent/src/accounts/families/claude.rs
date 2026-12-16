use std::time::Duration;

use crate::accounts::family::{
    AccountFamily, AccountFamilySpec, BoxFuture, ConfigMountKind, LoginMode, QuotaReadResult,
};
use crate::accounts::isolation::{CheckReport, reports_logged_out};
use crate::accounts::usage::fetch_claude_oauth_usage_outcome;
use crate::accounts::{Account, AccountBackend, AccountStore};

const SPEC: AccountFamilySpec = AccountFamilySpec {
    id: "claude",
    cli_program: "claude",
    login_args: &["auth", "login"],
    status_args: &["auth", "status"],
    login_mode: LoginMode::InteractiveExit,
    remote_login_hosts: &["claude.ai", "console.anthropic.com"],
    isolation: ConfigMountKind::EnvDir {
        env_var: "CLAUDE_CONFIG_DIR",
        home_subdir: None,
        host_dotdir: ".claude",
    },
    env_remove: &[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ],
    quota_max_age: Duration::from_secs(120),
    quota_groups: &[],
    in_band_quota_warnings: false,
    capacity_factor: 1.0,
};

pub(in crate::accounts) struct ClaudeFamily;

pub(in crate::accounts) static CLAUDE_FAMILY: ClaudeFamily = ClaudeFamily;

fn extract_claude_json(detail: &str) -> Option<serde_json::Value> {
    let trimmed = detail.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed)
        && v.is_object()
    {
        return Some(v);
    }
    let mut fallback = None;
    for (idx, _) in detail.match_indices('{') {
        let mut stream =
            serde_json::Deserializer::from_str(&detail[idx..]).into_iter::<serde_json::Value>();
        if let Some(Ok(v)) = stream.next()
            && v.is_object()
        {
            if v.get("loggedIn").is_some() || v.get("loginExpiresAt").is_some() {
                return Some(v);
            }
            if fallback.is_none() {
                fallback = Some(v);
            }
        }
    }
    fallback
}

impl AccountFamily for ClaudeFamily {
    fn kind(&self) -> AccountBackend {
        AccountBackend::Claude
    }

    fn spec(&self) -> &'static AccountFamilySpec {
        &SPEC
    }

    fn parse_status(&self, success: bool, output: &str) -> CheckReport {
        let logged_out = reports_logged_out(output);
        CheckReport {
            logged_in: success && !logged_out,
            detail: output.to_string(),
        }
    }

    fn classify_health(&self, logged_in: bool, detail: &str) -> (bool, Option<u64>) {
        let json = extract_claude_json(detail);
        let json_logged_out = json
            .as_ref()
            .and_then(|v| v.get("loggedIn"))
            .and_then(serde_json::Value::as_bool)
            == Some(false);
        let logged_in =
            logged_in && !super::super::isolation::reports_logged_out(detail) && !json_logged_out;
        let login_expires_at = if logged_in {
            json.as_ref()
                .and_then(|v| v.get("loginExpiresAt"))
                .and_then(serde_json::Value::as_str)
                .and_then(|s| super::super::usage::iso_at(s.trim().as_bytes()))
        } else {
            None
        };
        (logged_in, login_expires_at)
    }

    fn fetch_quota<'a>(
        &'a self,
        store: &'a AccountStore,
        account: &'a Account,
    ) -> BoxFuture<'a, QuotaReadResult> {
        Box::pin(async move {
            QuotaReadResult {
                outcome: fetch_claude_oauth_usage_outcome(store, account).await,
                native: None,
            }
        })
    }
}
