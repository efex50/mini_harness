> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# ChatGPT accounts and dotfiles isolation

Slice 2 builds on the merged Codex ACP preset. These decisions supersede the mount and timeout proposals in the earlier plan and TODOs. No new backend, OAuth client or model prompts.

## Two disjoint work packages

Paths below use H = crates/harness-agent/src, S = crates/server/src. Each agent owns its tests in its own files.

1. **A lands first.** Owns H/settings.rs, new H/settings/account_isolation.rs, AGENTS.md and crates/harness-agent/architecture.md. Implement settings, the complete mount policy, tests and documentation. Publish the policy independently of AccountBackend. Stage the docs for release with B.
2. **B lands second.** Owns H/accounts/{mod,isolation,launch,usage,tests}.rs, new H/accounts/chatgpt.rs, H/oneshot.rs, src/account_cli.rs, S/db/stores.rs, S/admin/agent/session.rs, S/account_health.rs and S/telegram/accounts.rs. Wire A into the existing planner, add the family and all exhaustive arms together. B alone edits isolation.rs and accounts/tests.rs. Release both packages together.

## A · Shared contract and policy

In settings.rs declare `mod account_isolation;`, publicly re-export AccountIsolationMode and re-export the remaining policy API crate-wide. Add `#[serde(default)] pub account_isolation: AccountIsolationMode` beside HarnessSettings.account_strategy. JSON uses `"account_isolation": "dotfiles"` or `"strict"`. No CLI override. Exact interface imported by B from crate::settings (derive Debug, Clone, Copy, PartialEq, Eq for both enums).

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountIsolationMode { #[default] Dotfiles, Strict }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigTarget { Host, Claude, Gemini, Codex }
pub(crate) fn account_isolation_from(path: &Path) -> anyhow::Result<AccountIsolationMode>;
pub(crate) fn needs_bwrap(mode: AccountIsolationMode, target: ConfigTarget,
    has_accounts: bool) -> bool;
pub(crate) fn isolation_prefix(mode: AccountIsolationMode, target: ConfigTarget,
    root: &Path, home: Option<&Path>, user_home: Option<&Path>,
    has_accounts: bool, bwrap: bool) -> anyhow::Result<Option<Vec<String>>>;
```

Read the key once per launch from default_settings_path() in isolation::launch_plan, using account_isolation_from via spawn_blocking. Missing file or absent key selects Dotfiles. Deserialize a narrow struct with this field and serde default. Reject unreadable/malformed files, null or unknown mode with a fixed safe error. General load_settings_from silently defaults on parse failure, so avoid it for this decision. Tests inject mode directly, with Dotfiles for cfg(test) runtime calls.

R = store.root(), Hm = store.home(name), C = Hm/codex, U = absolute nonempty HOME. P and args are original argv elements. Direct means P args. Every wrapped row expands to `bwrap PREFIX -- P args`. isolation_prefix returns only PREFIX or None. Expand paths literally as separate UTF-8 arguments, without shell or tilde expansion.

| Target | Dotfiles | Strict |
|---|---|---|
| Host (no selected account) | direct, skip registry lookup | direct if registry empty, otherwise B0 --tmpfs R |
| Claude | direct | B0 --tmpfs R --bind Hm Hm --tmpfs U/.claude |
| Gemini (Agy) | --dev-bind / / --bind Hm U/.gemini | B0 --tmpfs R --bind Hm U/.gemini |
| Codex (Chatgpt) | direct | B0 --tmpfs R --bind C C --tmpfs U/.codex |

B0 expands exactly to `--die-with-parent --unshare-pid --bind / / --dev-bind /dev /dev --proc /proc`. Dotfiles Agy uses the existing interactive CLI base. Strict preserves existing masks and extends them to Codex. Require working bwrap for every wrapped row, including strict Host with registered profiles. This deliberately closes the old optional Claude/Host fallback. Require U only where referenced. Reject invalid paths, missing required homes, failed capability checks or failed mounts. Never retry direct. No changes to the harness shell sandbox or WorkspaceGuard.

### Documentation text

Replace the two account path and spawn bullets in AGENTS.md §3.2, retaining human-only mutation and all unrelated rules.

> - WorkspaceGuard::check_scope always denies `<data>/accounts`, including with allow_outside=true. The harness shell sandbox keeps its account-root mask. Agent CLI processes default to dotfiles. Claude and Codex use config environment variables. Agy requires bwrap to bind its profile at ~/.gemini. Dotfiles adds no tmpfs masks. Native tools running as the same user may read other profiles.
> - Strict mode masks the account root when profiles exist, exposes only the selected config there or at its CLI destination, and masks the corresponding host Claude or Codex directory. Required binds and masks fail closed. Both modes remove inherited provider credentials on every named spawn. Account mutation and login remain human-only. ChatGPT device login requires a local interactive terminal.

In architecture.md §4.8 document the settings default, table, strict prerequisites, native-tool risk, launch_plan reuse for ACP/CLI/status/quota, Codex → chatgpt, private CODEX_HOME, terminal login, status-only health and 120 s refresh. Separate quota snapshots from local token windows. Shared OS credential stores remain a risk even under strict mounts.

## B · Integration and identity

- H/accounts/mod.rs declares private `mod chatgpt;`. Append `AccountBackend::Chatgpt`. Existing lowercase serde and clap::ValueEnum give `chatgpt`. Add label() → "chatgpt" and split BackendPreset::Codex → Some(Self::Chatgpt) from OpenCode/Custom → None. No registry migration. Upgrade readers before registering profiles.
- In AccountStore::add create C with create_private_dir after Hm, before registry save, disabled with normal tags and priority. Require real private directories (0700 on creation, Unix effective owner, no group/other access, no symlinks) for Hm and C at registration and use. Add owner validation since check_mode currently checks permission bits only. On precommit failure remove only newly created empty directories, child first. Never import host credentials or sessions.
- S/db/stores.rs parse_account_backend accepts "chatgpt", keeps unknown values erroneous. Mirror writes use label(). No schema change.
- Add `pub fn quota_max_age(self) -> std::time::Duration` on AccountBackend. Claude | Chatgpt → 120 s, Agy → 300 s. Replace all three matches in H/accounts/launch.rs plan_account_launch_with_store, H/oneshot.rs refresh_quota_once and S/admin/agent/session.rs. Preserve strategy, pin and bound-resume guards. Existing family checks handle pins and affinity. Keep router.rs and weight.rs unchanged.
- H/accounts/isolation.rs keeps public launch_plan, login_plan, check and their signatures stable. Replace local bwrap_base and mount construction with A's policy. Exact internal signature follows.

```rust
pub(super) fn build_plan(store: &AccountStore, account: Option<&Account>,
    user_home: Option<&Path>, program: String, args: Vec<String>,
    bwrap: bool, mode: AccountIsolationMode) -> anyhow::Result<LaunchPlan>;
```

Map None/Claude/Agy/Chatgpt to Host/Claude/Gemini/Codex. Compute has_accounts as true for named, otherwise only query store.list() for strict Host and propagate errors. In launch_plan consult bwrap_caps only for potentially wrapped rows (strict Host may probe before listing). In build_plan validate names and private paths, call isolation_prefix, append separator and original argv once, preserve label_program/label_args. Propagate named errors through local and remote launch. Leave unconfigured raw launch paths outside the planner unchanged.

Host leaves env unchanged. Named plans set MH_ACCOUNT and respectively CLAUDE_CONFIG_DIR=Hm, no extra variable for Agy, CODEX_HOME=C for Chatgpt. Remove before setting in both modes. Use a common static env_remove list including ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN, CLAUDE_CODE_OAUTH_TOKEN, GEMINI_API_KEY, GOOGLE_API_KEY, GOOGLE_APPLICATION_CREDENTIALS, GOOGLE_CLOUD_PROJECT, OPENAI_API_KEY, CODEX_API_KEY, OPENAI_BASE_URL, OPENAI_API_BASE, OPENAI_ORG_ID, OPENAI_ORGANIZATION, OPENAI_PROJECT, OPENAI_PROJECT_ID, OPENAI_ACCESS_TOKEN, CODEX_ACCESS_TOKEN, CODEX_AUTH_TOKEN, AZURE_OPENAI_API_KEY and AZURE_OPENAI_ENDPOINT. Override inherited CODEX_HOME on Chatgpt. Change LaunchPlan.env_remove to Vec<std::ffi::OsString> and command_with_inherited_stdio's env_remove parameter to &[OsString]. Convert static names and extend named plans with every inherited GOOGLE_* key from vars_os() in launch_plan, never storing values. Inject synthetic keys in tests. Existing ACP, admin, remote and Telegram loops accept OsString. Update contains assertions accordingly.

### Human CLI and health

- src/account_cli.rs Add.backend already uses value_enum. Keep refuse_if_subagent and --no-login. For interactive Chatgpt require terminal stdin/stdout/stderr before registration, use login_plan → `codex login --device-auth` with inherited terminal only. Never capture, relay or persist device instructions. Bound wait to 10 minutes, kill and reap on timeout. Only successful exit plus verified check enables. Agy alone polls. No new login subcommand.
- Replace CliLaunchPlan/build_cli_launch_plan duplication with async cli_cmd calling accounts::launch_plan on the resolved profile and Claude/Agy/Chatgpt → claude/agy/codex plus untouched trailing args. Keep inherited stdio and exit propagation. Remove redundant PATH and directory helpers, adapt cli_cmd_with tests. Require a terminal for Chatgpt account cli invocations to prevent device login through redirected passthrough arguments. Existing check_cmd, usage and weight display consume shared reports.
- isolation::check Chatgpt runs `codex login status` under the same plan, stdin and stderr null, bounded stdout (8 KiB plus overflow sentinel), 10 s timeout, kill/reap. Avoid combined run_isolated output. Add `pub(super) fn chatgpt_status(success: bool, stdout: &str) -> anyhow::Result<CheckReport>`. Only exit 0 and trimmed stdout exactly "Logged in using ChatGPT" succeeds. Explicit logged-out or API-key status returns false. Unknown, mixed, contradictory or infrastructure failures return a fixed error. Emit only fixed detail strings, never captured data.
- H/accounts/usage.rs classify_check Chatgpt → (success, None) using report.logged_in. In probe_account_health and refresh_idle_accounts skip inconclusive Chatgpt errors before mark_refreshed. S/account_health.rs run_monitor drops first-pass Chatgpt failures lacking a matching name/family confirmation before merge_recheck. Preserve recovery, dedup and Claude-only expiry. Never toggle enabled from health.
- S/telegram/accounts.rs use backend.label() for backend_label including list/audit. Keep add restricted to claude|agy. Explicitly direct chatgpt to local CLI in help and parse error, reject before prepare_add mutates or starts login. Keep LOGIN_HOSTS unchanged. No device code or login URL forwarding. Preserve existing admin and step-up checks.

## B · Short-lived quota client

H/accounts/chatgpt.rs uses harness_core::error::{FetchFailure, FetchOutcome, SkipReason} and Tokio I/O.

```rust
pub(super) async fn fetch_chatgpt_usage(store: &AccountStore, account: &Account)
    -> FetchOutcome<Vec<QuotaBucket>>;
async fn read_limits<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut R, writer: &mut W, expected_home: &Path)
    -> Result<Vec<QuotaBucket>, FetchFailure>;
pub(super) fn parse_chatgpt_limits(result: &serde_json::Value)
    -> Result<Vec<QuotaBucket>, FetchFailure>;
fn reset_iso(unix_secs: u64) -> Option<String>;
```

1. First statement returns Skipped(SkipReason::Test) if cfg!(test), before settings, environment, filesystem, process or network access. Guard new real status execution similarly. Never read auth.json. Use launch_plan for `codex app-server`, neutral cwd /, apply env_remove then env_set, piped stdin/stdout, null stderr, kill_on_drop(true).
2. One absolute deadline from entry. Allow 2.5 s through planning, spawn and exchange, reserve 250 ms for cleanup inside the 3 s refresh round. A supervisor task owns Child, watches caller cancellation via oneshot sender.closed(), closes pipes and start_kill + wait on all exits including success. On cleanup overrun keep waiting in a detached reaper owning Child. Never leave a dialogue running after JoinSet cancellation.
3. Serialize one JSON object per LF, flush each write. Use fill_buf/consume with a hard 256 KiB per frame including LF, 64 inbound frames total and 1 MiB aggregate. Reject oversized or unterminated lines before further allocation. Require matching numeric id and object result, skip only well-formed id-less notifications. Reject requests, wrong ids, RPC errors, malformed JSON and premature EOF.
4. Send id 1 initialize with params.clientInfo = {name: "mini_harness", version: env!("CARGO_PKG_VERSION")}. If result.codexHome is returned require it equals C. Send initialized notification without id, then id 2 account/read with {}. Require result.account.type exactly "chatgpt" before id 3 account/rateLimits/read with {}. Ignore planType. No retries, prompts, raw frame logs or credential extraction.
5. Return Fresh only for valid buckets. Map deadline to Unavailable(Timeout), missing/wrong identity or explicit auth denial to Unauthorized, malformed protocol or data to Parse, other spawn/I/O/service failures to Network. Use fixed safe errors and redact_secrets at external boundaries.
6. Parse result.rateLimits only. Skip absent/null primary or secondary. Require object and positive integer windowDurationMins per present window. Ignore unsupported durations. Match 300 → 5h and 10080 → 7d independent of order. Reject duplicate supported durations, empty supported set or any malformed supported window. Require numeric finite usedPercent in [0,100], allow fractions. Emit in 5h then 7d order, remaining_pct = Some(100.0 - used), disabled = false, detail = None.
7. Missing/null resetsAt gives None. Otherwise require unsigned integer Unix seconds representable through 9999-12-31T23:59:59Z, reject milliseconds, negatives and overflow. Format UTC YYYY-MM-DDTHH:MM:SSZ via checked civil-date conversion compatible with usage::iso_at. Preserve past resets. No group prefix, fabricated windows or changes to UsageWindow.
8. H/accounts/usage.rs refresh_quota_cache adds Chatgpt inside existing RefreshClaim/JoinSet, returning only Fresh buckets, otherwise empty. usage_report shares Claude's outcome branch with a family-specific fetch, native=None. Clone Fresh into live before with_cached_fallback and quota_view. Never stamp stale data fresh, clear a good snapshot on failure or treat a probe error as exhaustion.

## Mock-only acceptance tests

Use synthetic private temp stores, injected settings/HOME/capabilities, in-memory SQLite, duplex streams, fake child lifecycle and deterministic deadlines. No installed providers, real accounts, bwrap execution or network.

| Owner and test | Assertions |
|---|---|
| A isolation_settings_defaults_and_errors | Missing, both values, round-trip, invalid key value and malformed file |
| A isolation_prefix_matrix | Exact argv for every row, empty/populated Host, no masks in Dotfiles |
| A required_mounts_fail_closed | Missing bwrap, HOME or unsafe paths fail only where required |
| B account_family_roundtrip | Old registry, clap chatgpt, Codex pin, wrong family rejection, DB mirror and all ages |
| B chatgpt_private_home | Disabled creation, rollback, unsafe owner/mode/symlink rejection |
| B named_plans_both_modes | Update existing build_plan calls with explicit mode, verify labels, argv, scrubs, MH_ACCOUNT and distinct C paths |
| B device_login_requires_tty | Subagent, redirected streams, skipped login, timeout and failed verification never enable |
| B chatgpt_status_matrix | Exact stdout, exit mismatch, API key, mixed output, stderr-only and secret-free detail |
| B limits_dialogue | Request order, flush, notifications, optional home mismatch, wrong identity stops before limits |
| B limits_bounds_and_cleanup | Fragmented frames, overflow, flood, EOF, wrong id, RPC error, stall, cancellation and reap |
| B limits_windows | Reversed and single windows, unknowns, duplicates, percent edges, reset round-trip, invalid units, quota_score minimum |
| B quota_fallback_preserves_timestamp | Test guard skips I/O, only fresh writes, stale note and unchanged age |
| B chatgpt_health_and_labels | Two confirmed failures, missing recheck, recovery once, no expiry, Telegram label and blocked add |
