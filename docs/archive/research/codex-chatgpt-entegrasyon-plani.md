> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Codex ACP and ChatGPT subscription accounts

## Decision and evidence

Implement **`codex` via codex-acp** and **`chatgpt` as its account family**. Use the official CLI for device login, status and a short-lived app-server quota probe. Ship only ACP for inference. Keep OpenCode independent. Example human workflow after implementation

```sh
mini_harness account add work --backend chatgpt
mini_harness account check work
mini_harness account usage work
mini_harness --backend codex --account work --model gpt-6.3-astra --reasoning medium -p 'Review the changes'
```

Evidence comes from the supplied host observations (codex-cli 0.177.4, codex-acp 2.14.1, OpenCode 1.19.4) and static repository inspection. Custom ACP already demonstrated MCP injection, tools and resume. The observations do **not** establish exclusive MCP execution, independent simultaneous accounts, effective effort after a switch, or OpenCode subscription compatibility. No CLI, build, network, legal terms or credential checks were performed for this report. Line numbers below refer to the inspected tree. A = `crates/harness-agent/src`, S = `crates/server/src`, N = `crates/client/src/nvim_bridge`, W = `crates/worker/src/fleet/worker`.

## 1. Registration and exhaustive edits

Each line identifies the match expression or existing neighboring arm. Replace duplicated age matches with the single method below. Wildcard and string dispatch sites follow separately.

| File and line | Required change |
|---|---|
| A/config.rs:12–18,23,45,156 | Add `BackendPreset::Codex`, display `"codex"`, update parse error and test-only resolver match. Retain kebab-case serde. At 156 call the injected resolver with no host home. Production 127–139 already dispatches via provider. |
| A/backends/mod.rs:3,39,49,54 | Declare `pub mod codex`, append provider to all and picker lists, add `BackendPreset::Codex => Some(&codex::CODEX_BACKEND)`. Keep existing picker membership otherwise. |
| src/main.rs:87,101,115 | Add `CliBackend::Codex` with clap name `codex` and alias `codex-acp`, map to preset and canonical string. Mirror alias on the preset's clap derive. |
| A/tools/roles.rs:93 | `BackendPreset::Codex => Ok("codex")` in primary_backend_id. |
| A/tools/subagent/advisor.rs:48 | `BackendPreset::Codex => Some(CODEX_DEFAULT_MODEL.to_owned())`. |
| A/accounts/mod.rs:64–69,74,82 | Append `AccountBackend::Chatgpt` with explicit serde and clap name `chatgpt`. Map `BackendPreset::Codex => Some(Self::Chatgpt)` and `Self::Chatgpt => "chatgpt"`. OpenCode and Custom remain None. |
| A/accounts/isolation.rs:51,60,105 | Add Chatgpt arms for login, check and wrapped launch respectively. |
| A/accounts/launch.rs:138, A/oneshot.rs:308, S/admin/agent/session.rs:56 | Replace all three matches with `family.quota_max_age()`. |
| A/accounts/usage.rs:794,863,1319 | Add Chatgpt for background refresh, live report and health classification. |
| src/account_cli.rs:388 | Add Chatgpt interactive CLI plan, sharing isolation with login and ACP. |
| S/db/stores.rs:79 | `"chatgpt" => Ok(AccountBackend::Chatgpt)` in parse_account_backend. Test persisted rows. |

### Provider and transport boundary

- New A/backends/codex.rs follows A/backends/opencode.rs:61–135 and claude.rs:148–195. Define `pub struct CodexBackend;`, `pub static CODEX_BACKEND: CodexBackend = CodexBackend;`, `pub const CODEX_DEFAULT_MODEL: &str = "gpt-6.3-astra";`, `CODEX_DEFAULT_EFFORT: &str = "medium"`, `CODEX_MODELS: &[CatalogModel]` and `CODEX_REASONING_LEVELS: &[&str]`. Implement all BackendProvider methods at A/backends/mod.rs:19–36, display “OpenAI Codex (ACP)”, aliases `["codex","codex-acp"]`. Keep `chatgpt` exclusively a family label.
- Seed base IDs `gpt-6.3-astra`, `gpt-6.2-sol`, `gpt-6.2-astra`, `gpt-6.1-terra`, `gpt-6.1-sol`, `gpt-6-astra`, `gpt-6-sol`, `gpt-6-luna`, `gpt-5.6-luna`. Seed low, medium, high, xhigh, max, ultra, persistent. Treat this as offline discovery only. A/backends/mod.rs:93 already prefers nonempty live data. Revalidate effort against each model's live options.
- Add `pub(crate) fn resolve_codex_command_with_parts(cmd: Option<&str>, path: Option<&OsStr>, home: Option<&Path>) -> anyhow::Result<(String, Vec<String>)>`. Preserve trusted explicit CLI command precedence, then nonblank `CODEX_ACP_CMD` via `split_command_line`, then executable `codex-acp` on trusted PATH, then `$HOME/.local/bin/codex-acp` before isolating HOME. Resolve absolute executable, accept installed symlinks, reject untrusted relative PATH entries for account launches. No `acp` argument. Fail with installation guidance if absent. Avoid automatic npx downloads, version drift, false installed checks and concurrent install races. A human can explicitly configure `npx -y @agentclientprotocol/codex-acp@2.14.1` in a trusted environment. Resolve the separate `codex` CLI similarly for account operations. Never accept model-supplied commands, env overrides or project binaries for a credentialed launch.
- New A/codex_transport.rs, declared in A/lib.rs. Define `pub(crate) enum CodexTransport { Acp }`, `pub(crate) fn codex_transport() -> CodexTransport`. Route **before** ACP spawn/pooling in A/acp/mod.rs (account_launch:1966, pool_key_for:2001) and mirror at server launch boundaries. Keep provider resolution ACP-only. Extract transport-neutral selection (account, lease, policy, cwd, model, effort) from wrapping the chosen executable. Future variants `AppServer` then `ExecJson` need distinct drivers behind a session facade with open/resume, prompt/event stream, approval, cancellation, close and capability reporting. Never pipe non-ACP output into the ACP parser. B translates official JSON-RPC threads/turns. C parses `codex exec --json` events as bounded one-shot, rejecting unsupported interactive, MCP, sandbox or resume requirements. Include transport in pool/history identity, default old Codex records to ACP. Retry only eligible startup/protocol failures before prompt acceptance or side effects. Never retry auth, quota, denials or ambiguous partial turns through another transport. Preserve identity, deadline and restrictions. Never translate session IDs across transports. Separate provider failover from this ladder.

## 2. ACP negotiation and policy

A/acp/types.rs:174–226 already reads config options before legacy models. Add `"reasoning_effort"` to the id alternatives alongside thought_level, effort and reasoning, even without a category. Keep full-snapshot clearing and legacy update behavior. Ignore fast-mode unless explicitly implemented. Test with both representations in one response.

1. On new/load/fork and reconnection, enforce the mode before any prompt. Use the live config model list with base IDs. A/acp/mod.rs:773–781,1140–1148,1395–1469,1475–1515 already support ordered model then reasoning. Send `session/set_config_option` with configId `model`, value `gpt-6.3-astra`, merge returned options and updates, then configId `reasoning_effort`, value `medium`. Confirm effective values when reported. Reapply effort after model changes. Preserve unchanged-model effort updates.
2. Only if config selection is unavailable and the live legacy catalog contains the exact pair, pass `gpt-6.3-astra[medium]` to `session/set_model` once. Add `fn legacy_codex_id<'a>(base: &str, effort: &str, live: &'a [ModelInfo]) -> Option<&'a str>`. Resolve the pair before base-only validation. Never infer success from a suffix or silently drop an explicit effort. Avoid generic fallback on permission/validation errors. A/acp/mod.rs:2164–2256 currently emits errors and can continue on defaults. Propagate explicit Codex mismatches before prompting. Apply identical rules at S/admin/agent/models.rs:29,93–130 and session.rs:607 onward.
3. A/capabilities.rs:46,53–77 needs Codex-specific image-only fallback for absent model and known GPT-6/GPT-5.6 catalog entries before generic GPT-5 classification. Intersect at 81–97. Embedded context alone does not prove PDF or audio support. Test unknown models conservatively. Keep MCP stdio injection at A/acp/types.rs:618,641 as verified. Advertised ACP and HTTP support permits future negotiation, SSE is unavailable.

### Permission mapping

`crates/harness-core/src/permission.rs:7` defines AutoRead, Plan, Ask and AutoAll. FullAuto belongs to the Main Agent. Keep native capabilities at the minimum independently of MCP approval policy.

| Harness setting | Codex mode by default | Effect |
|---|---|---|
| ask | read-only | Harness prompts for controlled operations. |
| auto-read | read-only | Harness auto-approves eligible reads and asks for mutations. |
| plan or tool-less | read-only | Restrict or omit MCP and deny native execution. |
| auto-all | read-only | Harness can authorize permitted MCP writes inside scope. Provision retains its separate gate. |
| full-auto | read-only | Human Admin step-up enables existing Main Agent approvals, including provision and worker scope. Preserve restart downgrade to Ask and role checks. |

Only consider `workspace-write` for explicitly enabled native tools in a separately confined local workspace. Keep `agent` (adapter default auto-review) and `agent-full-access` out of automatic mapping. Do not treat FullAuto as host access. Add `pub fn codex_mode_target(permission: PermissionMode, allow_agent_tools: bool) -> &'static str` in A/acp/types.rs, initially returning read-only for all. Use session/set_mode with config option mode fallback on unsupported method only. Require acknowledged effective mode. A/acp/mod.rs:95,1710–1750 best-effort plan toggling cannot enforce this. Never restore a more permissive saved mode. Recheck on updates.

**Native-tool release condition.** A/acp/types.rs:529–537 disables client FS/terminal, A/acp/callbacks.rs:530,606 blocks client methods and foreign permission requests, and A/acp/mod.rs:2275 only installs strict metadata for Claude. None proves that adapter-internal shell, file reads or apply_patch are disabled. Both tool sets may coexist. Read-only can still permit reads and commands. Require a verified adapter-side native tool allowlist/disable mechanism or a constrained adapter build exposing only approved MCP. Reject strict launches if exclusivity cannot be established, including named accounts, advisors and tool-less runs. Verify MCP edits still succeed when authorized. A prompt or a tool-call notification is insufficient enforcement.

S/remote.rs:1233–1249,1396–1425,1463,1655 must enforce this server-side including recovery. Strip untrusted metadata, preserve Claude handling, validate MCP endpoints, block client mode escalation, auth/login/logout, directory expansion and arbitrary config changes. Gate prompts until policy is installed. S/admin/agent/session.rs:852 needs equivalent enforcement for its separate session initialization. Keep WorkspaceGuard, lease, scope, skill mounts and shell bwrap in force. The account wrapper at A/accounts/isolation.rs:172 binds / writable. It isolates identities only partially and cannot substitute for the harness shell sandbox.

## 3. ChatGPT identity, quota and health

### Account lifecycle

- Keep the existing registry shape, priority/tag defaults and lowercase old values. A/accounts/mod.rs:204,217–245 already creates a disabled private home. For Chatgpt create a private `codex` child during human registration, reject symlinks and wrong owner/mode, clean up only directories just created on failure. Never copy host config, auth or sessions. Old registries load unchanged. Older binaries may reject new values, so upgrade readers before adding profiles. Reject unknown families rather than guessing. Test serde JSON, clap and DB separately.
- A/accounts/isolation.rs:35–71,79–169. Factor `pub fn chatgpt_plan(account_home: &Path, user_home: &Path, program: String, args: Vec<String>, bwrap: bool) -> anyhow::Result<LaunchPlan>` for named launches. Set `CODEX_HOME=<account_home>/codex`, set MH_ACCOUNT in build_plan, isolate HOME and XDG data/config/cache/state, deny shared credential stores, keyring sockets and host fallback. Ensure file-backed auth actually stays inside this directory. Verify with two synthetic homes before rollout. Require working bwrap for named ACP, status, login, app-server and interactive CLI. Fail closed on missing executable, bind failure, invalid home or unsupported credential isolation.
- Build a minimal mount namespace with trusted runtime files, CA/DNS, private tmp/proc, required MCP transport and narrowly scoped workspace view. Mask the accounts root with tmpfs, rebind only the selected codex directory read-write at its original absolute path, hide host ~/.codex and all other identity directories. Resolve required runtime symlinks before hiding HOME. No unrestricted host-root bind for native tools. Keep account paths hard-denied to WorkspaceGuard even with allow_outside, and masked inside harness shell. Only trusted provider processes may access their own auth. If native commands can read it, block the integration until that path is closed.
- Prefer env_clear plus a reviewed allowlist on all named Codex paths. Explicit removals include inherited CODEX_HOME before assignment, OPENAI_API_KEY, CODEX_API_KEY, OPENAI_BASE_URL, OPENAI_API_BASE, OPENAI_ORG_ID, OPENAI_ORGANIZATION, OPENAI_PROJECT_ID, OPENAI_ACCESS_TOKEN, CODEX_ACCESS_TOKEN, CODEX_AUTH_TOKEN, AZURE_OPENAI_API_KEY, AZURE_OPENAI_ENDPOINT, ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN, CLAUDE_CODE_OAUTH_TOKEN, GEMINI_API_KEY and all GOOGLE_* names. Also exclude host provider/config overrides, injected runtime options and unrelated server secrets. A/accounts/isolation.rs:24 stores static keys, so literal wildcards cannot work. Centralize final environment application, filter extra_env **before** applying account-owned values. A/acp/process.rs:200–207 currently adds extra_env after removals. Cover S/remote.rs:1189, S/admin/agent/session.rs:713, src/account_cli.rs:145 and probe subprocesses. Preserve necessary harness restrictions, including depth. Do not expose secret values through labels or argv.
- src/account_cli.rs:130,181–219,297–309,378–477. Preserve human-only guard and --no-login. Run `codex login --device-auth` only from an authorized local human terminal. Route device instructions directly to the controlling terminal, never through captured stdout, logs, chat, history or audit. Refuse noninteractive device login. Bound the wait and reap the child. Leave Agy polling at 184,195 exclusive to Agy. Enable after successful verified ChatGPT login only. For `account cli` use the shared wrapper with `codex` and human arguments, extend preflight/error branches 462,477. Keep account mutations inaccessible from agents.
- Check via `codex login status` in the same isolation with closed stdin. Add `pub(super) fn chatgpt_logged_in(success: bool, output: &str) -> bool` matching a trimmed complete “Logged in using ChatGPT” line on stdout or stderr with successful exit. Reject API key, negative, ambiguous and unknown status. Return a fixed safe CheckReport.detail, never raw CLI output. Classify once, then return `(success, None)` for Chatgpt in usage.rs:1319 where success is already report.logged_in. No OAuth parsing or expiry guessing. Keep diagnostics bounded and apply `harness_core::fleet::redact::redact_secrets` at external boundaries even for sanitized failures.
- A/accounts/usage.rs:1347,1375 and S/account_health.rs:31,83,110,235 already support enabled-account probes, refresh accounting, a recheck and alert transitions. Keep expiry warnings Claude-only. Distinguish probe infrastructure errors from confirmed logout (currently Err maps to false at 1357). Skip inconclusive ChatGPT samples and avoid marking them refreshed, including recheck handling. No health-driven account mutation. S/telegram/accounts.rs:37,46,205,1099,1106 should use backend.label() for display and explicitly direct ChatGPT add to the human CLI before registration. The existing URL/pasted-code flow cannot safely perform device login. Preserve private Admin step-up and all role checks, including Web Admin.

### Quota protocol and routing

New A/accounts/chatgpt.rs, private module declared at A/accounts/mod.rs. Proposed functions

```rust
pub(super) async fn fetch_chatgpt_usage(
    store: &AccountStore, account: &Account,
) -> FetchOutcome<Vec<QuotaBucket>>;
async fn read_limits<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut R, writer: &mut W, expected_home: &Path,
) -> Result<Vec<QuotaBucket>, FetchFailure>;
pub(super) fn parse_chatgpt_limits(
    result: &serde_json::Value,
) -> Result<Vec<QuotaBucket>, FetchFailure>;
fn reset_iso(unix_secs: u64) -> Option<String>;
```

1. Return `FetchOutcome::Skipped(SkipReason::Test)` before any real host lookup in unit tests. Inject fake I/O below that boundary. Launch `codex app-server` via the same named plan, neutral cwd, piped JSON-RPC stdio, no prompts. A/accounts/isolation.rs:197 run_isolated collects combined output and is unsuitable for a dialogue. Use bounded newline frames (e.g. 256 KiB, 64 frames), flush each request, discard stderr safely, enforce an overall deadline inside the 3 s routing round, kill on drop and reap on all exits. Use spawn_blocking for filesystem work where needed. Keep raw JSON, account identifiers and stderr out of telemetry.
2. Send id 1 `initialize` with `params.clientInfo={name:"mini_harness",version:<crate version>}` using valid JSON serialization. Require matching result.codexHome. Send `initialized` notification without id, then id 2 `account/read`. Require result.account.type == "chatgpt". Treat planType as optional display metadata, never as identity. Send id 3 `account/rateLimits/read` with empty params. Match IDs, ignore bounded unrelated notifications, reject RPC errors, EOF, unexpected requests and bad shapes. Never answer an auth or approval challenge. Only return parsed buckets. ACP quota capability alone establishes no wire contract.
3. Read `result.rateLimits.{primary,secondary}` by windowDurationMins. Map 300 to label `5h`, 10080 to `7d`, regardless of order. Require finite usedPercent in 0..=100, set remaining_pct = Some(100.0 - used), disabled = false, detail = None. Convert valid resetsAt Unix **seconds** to UTC ISO 8601 ending Z compatible with usage.rs:321,575,1522. Missing reset gives None. Reject malformed or contradictory data, ignore unsupported durations and absent optional windows, require at least one valid bucket. Test 27% used → 73% remaining, 100% → 0%. Keep credits and rateLimitReachedType separate from percentages. Do not infer that both windows are depleted or that credits extend a window. Keep account emails and raw payloads out of AccountUsage.native.
4. A/accounts/usage.rs:769–813 uses RefreshClaim and parallel bounded updates. Return only Fresh buckets to this path. At 863 share Claude's `with_cached_fallback` and `quota_view` pattern (1140,1158), retaining fresh-only snapshot writes, no stale timestamp renewal. Use FetchFailure::Timeout, Unauthorized, Parse or Network as appropriate, never label a local probe failure as quota exhaustion. Leave rolling token/cost UsageWindow at 58,492 separate. Only supply QuotaBucket at 76. Labels and empty detail matter to chosen_window_buckets:596. Reuse quota_windows:562 and 30-minute snapshot cutoff at 124.
5. Add `pub fn quota_max_age(self) -> std::time::Duration` on AccountBackend with Claude 120 s, Agy 300 s, Chatgpt initially 120 s. Preserve pinned and bound resume exclusions. A/accounts/router.rs:290 already groups GPT, 322 keys by family, 586 handles pins, leases and rebind. A/accounts/weight.rs:91,108,152,300 consumes these windows unchanged. Keep native session/load within one identity. On authorized same-family rebind use existing sanitized history replay, never copy session files. Check A/acp/mod.rs:1966–2032 for account partitioning and invalidate pooled processes on profile replacement.
6. Do not fall back to a raw host command on named-account failures. Audit A/accounts/launch.rs:85, S/remote.rs:163,275,1164–1177 and S/admin/agent/session.rs:46–52. Distinguish unreadable store from an intentionally unconfigured local CLI. Permit host-default Codex only for explicit unpinned local use with no configured ChatGPT family and equivalent tool containment. Require configured identity for managed service use. Require eligible accounts and working isolation for automatic selection. Avoid spending a personal subscription merely because an adapter exists.

## 4. Role selection, discovery and remaining match sites

| Role | Proposed model | Effort |
|---|---|---|
| fast | gpt-6-luna | low |
| coder / middle_manager | gpt-6.3-astra | medium |
| designer | gpt-6.3-astra | high |
| research | gpt-6.2-astra | medium |
| advisor | gpt-6.3-astra | medium |

These are preferences, not performance measurements. Verify vision for screenshot research. Keep research read-only and enforce existing browser grants.

- A/settings.rs:258,264 add codex to ROLE_BACKENDS and SESSION_CAP_BACKENDS. At 268 canonicalize codex and codex-acp. At 286 add four role tuples. At 351 explicitly retain cap 1 until concurrent session isolation is tested. At 437,447–450 and 491,508–513 add both spellings to /role and subagent default-backend parsing and help. Target parsing at 235 uses from_preset. A/tools/role_catalog.rs:40 add Codex fallbacks using live exact base IDs first, then role-specific luna or astra fragments only for defaults. Validate requested effort and surface any substitution. Do not redirect explicit model requests.
- A/tools/roles.rs:98,115–137,166–168,176,300,332 extend diagnostics, family health and both auto orders. Append Codex last, preserving existing priorities and checking eligibility at every candidate source. S/remote.rs:275–287 mirrors health. Keep OpenCode's direct-ready exception separate. A/tools/subagent/advisor.rs:46–73,94–112,151 and src/main.rs:2180–2197,2559–2561 need consistent effective backend defaults. Add `pub fn advisor_defaults(backend: BackendPreset) -> (Option<String>, Option<String>)` in A/settings.rs, reuse existing Claude/Agy defaults and scope medium to Codex only. Respect explicit arguments, role selection and configured settings. Apply per target, including plain `advise --backend codex` when model omitted. Update src/main.rs:739 help. A/tools/subagent/args.rs:34,152–169 already accepts strings and core permission modes. No new FullAuto parse arm.
- Update A/tools/mod.rs:66,102,110,159,220 schema text, A/tools/subagent/prepare.rs:529, crates/client/src/session.rs:268 and src/agent_help.rs:47,70. S/admin/main_api.rs:409 extend SUBAGENT_BACKENDS to six entries and test at 721. W/managed.rs:256 append codex to ACP-enabled installed_backends, retain empty no-ACP variant at 264. Preserve worker-lite dependency boundary.
- N/accounts.rs:20–24 change array length to four, N/state.rs:13 add codex label and 122–126 append preset, N/tab_view.rs:251–255,463 add picker and help, N/settings.rs:89 add option. N/admin.rs:648–654 add chatgpt quota code e.g. GPT before the DeepSeek name heuristic. Update crates/client/nvim/dashboard/settings_model.lua:28 and picker/preview.lua:83,88. web/src/views/MainConfigView.vue:20 add codex and web/src/stores/accounts.ts:11 add chatgpt display code. Rebuild embedded UI on implementation.
- **Keep specialized branches unchanged.** src/main.rs:2527 handles OpenCode provider/model slashes. N/tab_view.rs:295 injects DeepSeek. A/accounts/usage.rs:939–984 is a synthetic DeepSeek balance row using an Agy placeholder. A/acp/mod.rs:695,1680 and S/remote.rs:1487 detect Agy in-band errors. A/oneshot.rs:729 is a negative test. A/settings.rs:922, crates/client/src/session.rs:793 and W/fleet_task.rs:325 concern Claude native compact. S/admin/api/helpers.rs:139 covers alias equivalence. No Codex arm belongs in these provider-specific conditions. Keep `session/load` distinct from compaction.

## 5. OpenCode ACP alternative

A/backends/opencode.rs:6–59,61–151 provides a free-model fallback catalog, provider/model IDs, reasoning choices minimal through max plus default, OPENCODE_ACP_CMD override and `opencode acp` via PATH or home install. A/tools/role_catalog.rs:49 prefers “free”. Its current registration has no named account family. Treat reported Plus/Pro support since roughly 1.1.11 as a hypothesis to test on 1.19.4. No login or policy entitlement follows from the installed version.

| Dimension | codex-acp | OpenCode ACP with reported ChatGPT login |
|---|---|---|
| Model and effort | Supplied live base IDs, effort selector and legacy pairs. | Require live provider-qualified IDs, explicit subscription selection and observed effort mapping. Current free fallback and generic effort catalog cannot establish equivalence. |
| MCP and tools | Working injected tools observed. Native tool exclusion needs verification. | Shares ACP injection path. Verify loaded MCP servers, permissions, internal tools, plugins, project configs and tool-less runs independently. Claude metadata offers no guarantee. |
| Plus quota | Official CLI probe under the identical CODEX_HOME yields 5h and 7d data. | No demonstrated Plus reader. DeepSeek balance is unrelated. Isolated OpenCode auth alone gives no verified way to call the Codex probe. Require supported provider quota API or separately authorized, identity-verified Codex login. Otherwise display unknown and exclude quota-based equivalence. |
| Resume | loadSession and successful -r observed. | Probe initialize, load and restart in the same isolated profile. Use bounded sanitized replay only where allowed. Neither provider can assume the other's IDs. |
| Isolation | One dedicated Codex home, verified by probe. | Per-account XDG_DATA_HOME so opencode/auth.json is separate. Also isolate HOME, XDG_CONFIG_HOME, XDG_CACHE_HOME, XDG_STATE_HOME, plugin/config paths, keyrings and API env. One auth file may contain multiple providers. Never share, translate or copy refresh tokens. |
| Maintenance | Adapter/API drift plus official CLI schema tests. | Additional OAuth provider/plugin, model naming, config, refresh and storage drift. Validate every upgrade. |
| Terms and operational risk | Official CLI login and quota path reduces credential handling. Adapter use and automation still require checking applicable terms. | Third-party subscription access and token handling require explicit verification of supported use and current provider terms. No compliance conclusion from an available login button. |

**Recommendation** Keep OpenCode available as its existing independent backend, outside the ChatGPT ladder. If later approved, prototype a distinct subscription-only provider binding with a human login, explicit profile namespace, pinned provider/model, no free/API-key substitution, verified account linking, quota parity and tool/resume acceptance tests. Never remap all OpenCode calls to Chatgpt. Never change providers to bypass a quota or authorization failure.

## 6. Three disjoint implementation assignments and acceptance tests

Agree on the signatures above first. Parallel patches can be developed independently, then integrated together before compilation because the enum changes span crate boundaries. Each owner edits only the paths assigned below, including inline tests.

1. **Provider and client protocol** owns A/backends/*, A/config.rs, A/capabilities.rs, A/acp/*, A/lib.rs, A/codex_transport.rs. Implement preset, resolver, catalog, option negotiation, strict mode and local spawn enforcement. Update A/backends/mod.rs:135,138 counts/order, config.rs:283,313,442 fixture calls and capabilities.rs:151. Test injected PATH/home with fake executables and symlinks, quoted overrides, missing adapter, both model shapes, no-category effort, stale updates, unsupported efforts, load/fork, policy rejection, identity-separated pooling and hostile extra_env. Use a scripted fake ACP peer following A/acp/mod.rs:2639–2664.
2. **Identity and usage** owns A/accounts/*, A/oneshot.rs, src/account_cli.rs, S/db/stores.rs, S/account_health.rs and S/telegram/accounts.rs. Implement shared plan, registry, age helper, CLI, quota parsing and probes. Unit-test legacy registry and DB round trips, disabled/no-login, strict API-key rejection, private directory/symlink handling, absent bwrap, two account plans, hidden host paths, timeout cleanup and synthetic secret redaction. Feed duplex fake JSON-RPC streams with reordered notifications, wrong home/type/id, missing windows, invalid reset, expired snapshot, exhausted quota, malformed/oversized frames and cancellation. Assert stale age, weighted routing, bound resume and alert deduplication. Add Codex to A/oneshot.rs:729 negative cases.
3. **Roles and consumers** owns A/settings.rs, A/tools/*, src/main.rs, src/agent_help.rs, S/remote.rs and S/remote/*, S/admin/*, W/managed.rs, crates/client/src/*, crates/client/nvim/* and the listed web/ sources and generated bundle. Wire defaults, CLI, remote/admin enforcement, worker discovery and UI. Test role aliases, explicit overrides, advisor defaults, auto order and unavailable accounts. Extend src/main.rs:3644–3668, N/tests.rs:1104,2599 and S/remote/account_tests.rs:556,868 fixtures. Test remote escalation rejection, admin setup order, reconnect, picker labels, digest and worker without ACP.

Guard new host-touching helpers with `if cfg!(test)` before host I/O, and inject temporary stores, paths, clocks and fake subprocess transports below the guard. No real HOME, provider, credential, device login or network in unit tests. Validate native-tool suppression separately in an isolated disposable environment with harmless fixture files, no real credentials, both permitted MCP and denied native actions, and two distinct identities. A passing mock alone cannot establish adapter enforcement.

During implementation run the AGENTS.md gates in order from the host after integration. Build the Web bundle with `cd web && bun run build` for embedded UI changes, run the headless Neovim suite at `crates/client/nvim/tests/run.lua`, and verify the final embedded artifact. No deployment is part of this plan.

```sh
cargo fmt --check
cargo check --workspace --all-targets
cargo check -p worker --no-default-features
cargo check -p worker-lite
cargo test --workspace
```
