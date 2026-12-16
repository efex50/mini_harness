use std::time::Duration;

use crate::accounts::chatgpt::fetch_chatgpt_usage;
use crate::accounts::family::{
    AccountFamily, AccountFamilySpec, BoxFuture, ConfigMountKind, LoginMode, QuotaReadResult,
};
use crate::accounts::isolation::{CheckReport, chatgpt_status};
use crate::accounts::{Account, AccountBackend, AccountStore};

const SPEC: AccountFamilySpec = AccountFamilySpec {
    id: "chatgpt",
    cli_program: "codex",
    login_args: &["login", "--device-auth"],
    status_args: &["login", "status"],
    login_mode: LoginMode::LocalDeviceOnly,
    remote_login_hosts: &[],
    isolation: ConfigMountKind::EnvDir {
        env_var: "CODEX_HOME",
        home_subdir: Some("codex"),
        host_dotdir: ".codex",
    },
    env_remove: &[
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "OPENAI_BASE_URL",
        "OPENAI_API_BASE",
        "OPENAI_ORG_ID",
        "OPENAI_ORGANIZATION",
        "OPENAI_PROJECT",
        "OPENAI_PROJECT_ID",
        "OPENAI_ACCESS_TOKEN",
        "CODEX_ACCESS_TOKEN",
        "CODEX_AUTH_TOKEN",
        "AZURE_OPENAI_API_KEY",
        "AZURE_OPENAI_ENDPOINT",
    ],
    quota_max_age: Duration::from_secs(120),
    quota_groups: &[],
    in_band_quota_warnings: false,
    capacity_factor: 1.0,
};

pub(in crate::accounts) struct ChatgptFamily;

pub(in crate::accounts) static CHATGPT_FAMILY: ChatgptFamily = ChatgptFamily;

impl AccountFamily for ChatgptFamily {
    fn kind(&self) -> AccountBackend {
        AccountBackend::Chatgpt
    }

    fn spec(&self) -> &'static AccountFamilySpec {
        &SPEC
    }

    fn parse_status(&self, success: bool, output: &str) -> CheckReport {
        chatgpt_status(success, output)
    }

    fn fetch_quota<'a>(
        &'a self,
        store: &'a AccountStore,
        account: &'a Account,
    ) -> BoxFuture<'a, QuotaReadResult> {
        Box::pin(async move {
            QuotaReadResult {
                outcome: fetch_chatgpt_usage(store, account).await,
                native: None,
            }
        })
    }
}
