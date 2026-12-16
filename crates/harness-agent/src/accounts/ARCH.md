<!-- synced_at: HEAD_AFTER_COMMIT -->
# accounts — Internal ARCH

Owns the named-account registry, routing, quota snapshots, per-account isolation and launch planning. Public contract: [`../../API.md`](../../API.md). Detailed rationale below is moved from the old crate overview.

## Files

| File | Responsibility |
|---|---|
| `mod.rs` | `AccountStore` (registry/state/usage/quota under `<data>/accounts`), `Account`, `AccountSummary`, `AffinityEntry`, name/priority validation; re-exports `family::*` (incl. `AccountBackend`). `AccountStore::add` derives any private config subdir from `family_for(backend).spec().isolation.home_subdir()`. Mutations are human-only. |
| `family.rs` | Read/plan/probe-only `AccountFamily` trait (no mutation APIs), `AccountFamilySpec`, `ConfigMountKind`, `LoginMode`, `QuotaGroupSpec`, `QuotaReadResult`, `BoxFuture`, `register_account_families!`, `AccountBackend` (`from_preset`, `label`, `as_db_str`, `from_db_str`, `quota_max_age`, `requires_local_device_login`), `all_families`, `family_for`, `parse_account_family_id`, `all_named_env_remove`. `backends::catalog::account_family` is the single source of truth for preset → family mapping. |
| `families/{mod,claude,agy,chatgpt}.rs` | Static `AccountFamily` specs and read/status/health/quota implementations (`CLAUDE_FAMILY`, `AGY_FAMILY`, `CHATGPT_FAMILY`). |
| `router.rs` | Strategies, session bindings, cooldown/health (reading `family_for` / `quota_groups` / `quota_group_for_model`), `select*` entry points, affinity hints. |
| `weight.rs` | Weighted `cache_robin`: weights, rendezvous score, caps, reserves, candidate tier/score evaluation, `quota_bucket_label` (via `family_for`), explanation tables. |
| `usage.rs` | Quota buckets/snapshots, in-band quota detection, usage windows, `family_for`/`all_families` dispatch (plus Claude OAuth helper, standalone `opencode/deepseek` host balance reader, and parsers), health probes, text formatting. |
| `launch.rs` | One local/remote launch path: quota refresh, account selection, command wrapping, pinned-account validation. |
| `isolation.rs` | bwrap launch plans and login/status probes driven by `family_for(...).spec()` and `AccountFamily::parse_status` (incl. `chatgpt_status`); named launches scrub `all_named_env_remove()` (checked equal to `NAMED_ENV_REMOVE`). |
| `chatgpt.rs` | Codex app-server quota fetch (`fetch_chatgpt_usage`). |

## State files

`registry.json` (accounts), `state.json` (session→account bindings, round-robin counter, account/group cooldowns, affinities), `usage.json` (hourly windows), `quota.json` (cached provider buckets, no secrets). `.lock` guards writes; never take the lock while already holding it. All files are read/merged under the store lock and written atomically.

## Account selection

Strategies: `failover` (registry order), `least_loaded` (in-flight, then 5h tokens), `round_robin`, `highest_quota` (5-point buckets, then in-flight, then priority), `cache_robin` (default, sticky affinity). `select*` uses pinned first, keeps a resume's bound account even while cooling, and otherwise picks among enabled, non-cooling, non-excluded accounts. Backends without a family get no account.

### Weighted `cache_robin`
Key `"{family}:{model_class}:{fnv1a64(cwd)}"`. A key stays bound while used within `ttl_secs` (sliding) or holding a live lease; subagents may inherit an eligible parent account.

```
w               = priority_factor × quota_factor × urgency_boost      (finite, > 0)
priority_factor = 100 / max(priority, 1)
quota_factor    = max((min(q5h, q7d) / 100) * capacity_factor, 0.02)   // unknown → max(capacity_factor, 0.02)
urgency_boost   = 1 + α · clamp(ratio − 1, 0, 2)
  ratio         = (q7d / max(hours_until_7d_reset, 1)) / reference_burn
  reference_burn= 100 % / urgency_reference_hours   // even weekly pace
```

- **Rendezvous:** `score = −w / ln(u)`, `u = hash(key, account) ∈ (0,1)`; highest wins. Deterministic per key; a weight change moves a proportional fraction. Ties break by priority then name; the round-robin counter is unused in weighted mode.
- **Health gate & capacity:** healthy = fresh combined score ≥ `low_quota_pct` (10), or unknown. Exhausted (< 1 %) and cooling accounts are filtered earlier. `quota_capacity_factor(family, model_hint)` reads `QuotaGroupSpec::capacity_factor` / `AccountFamilySpec::capacity_factor` (`agy/claude/gpt` = `0.25` vs `1.0` for `agy/gemini`, `claude`, `chatgpt`) so small-capacity buckets rank below large groups with >25 % remaining while staying usable as overflow.
- **Reserves:** `priority ≥ reserve_priority` (9999). Pool order: healthy non-reserve → healthy (incl. reserves) → all. A key bound to a reserve migrates back once a healthy non-reserve exists; spillover never enters reserves while one exists. Parent inheritance may still reuse a reserve parent (cache reuse wins).
- **Permanent migration:** bound account gone/cooling/excluded, low while a healthy exists, or a releasable reserve. Replacement is the weighted-rendezvous winner of the active pool.
- **Overload spillover** (keeps affinity): `cap_i = max(min_cap, ceil(overload_factor · (L+1) · w_i/Σw))`, `L` = total in-flight. Equal weights reproduce `(L+1)/n`.
- **Legacy mode** (`weighted = false`): round-robin cold allocation, unweighted rendezvous, old cap, no reserves.
- **Tunables** in `settings.json` → `cache_robin` (`weighted`, `urgency_alpha_pct` 50, `urgency_reference_hours` 168, `reserve_priority` 9999, `parent_affinity_min_quota_pct` 25); `CacheRobinTuning::effective()` reads them, defaults under `cfg!(test)`. Fixed: `ttl_secs` 300, `min_cap` 4, `overload_factor` 1.25, `low_quota_pct` 10.
- **Explanation:** `mini_harness account usage -v` appends `explain_cache_robin` “Routing weights” tables (split per `AccountFamilySpec::quota_groups`, e.g. `agy` groups so displayed percentages match routing) plus a “Role candidates” section with source and selection.

### Dynamic role ranking
`evaluate_account_candidate_in_store` returns a `CandidateTier` (`primary` → `reserve` → `default` → `low` → `unavailable` → `missing`) and the winning account's effective weight as `score` (0.0 unavailable/missing, 1.0 untracked default login). Pure read of registry/state/quota. Role candidate precedence: `<config>/server/main_agent/role_candidates.json` → `settings.role_candidates` → built-in defaults. Priority and all mutations stay human-only.

## In-band quota and resume rebinding

- Families with `in_band_quota_warnings = true` (currently `agy`) may end a turn “successfully” with a warning (`⚠ Individual quota reached. ... Resets in 2h9m7s.`). `AcpSession::send_prompt` (and server `remote.rs`) gates on `family_for(family).spec().in_band_quota_warnings`, checks the last `⚠` line with `in_band_quota_warning_text`, calls `note_failure_for_model` (`note_failure_for_model_capped` remotely) and returns `InBandQuotaError`. The cooldown persists in `state.json`; `parse_reset_time` parses the reset. `-p` exits `QUOTA_EXIT_CODE` (75).
- Every strategy skips accounts whose fresh (≤ 30 min) `quota.json` is below 1 % while a healthy family account exists (`exhausted_accounts`; read only), as well as accounts whose `(store.root(), account, family, quota_group)` entry in the in-memory `session_exhausted` map (`mark_session_quota_group_exhausted`, expiry from `parse_reset_time_now` or `SESSION_EXHAUSTED_DEFAULT_TTL_SECS` = 30 min fallback, lazily cleared when `now >= expires_at`) matches the requested group—isolating e.g. `agy/claude/gpt` from `agy/gemini`. With no model hint, the default bucket and all `quota_groups` across `all_families()` are checked. Task-local `with_excluded_accounts` / `current_excluded_accounts` skips already-failed accounts during failover retries. If all are exhausted, prior behavior is kept.
- An unpinned `-r <session>` bound to a cooling/exhausted account moves to another healthy same-family account; `session/load` then fails on that home, so the ACP layer falls back to `session/new` + JSONL replay and a status event names both accounts. A pinned account or no healthy alternative keeps the binding.

## Health probes

`probe_account_health` runs zero-LLM-token `isolation::check` per enabled account, classifies via `classify_check` (parses Claude `loginExpiresAt`, discards raw PII), returns `AccountHealth`, and records the refresh time so `refresh_idle_accounts` does not double-run. `probe_account_health`, `refresh_idle_accounts` (returning `0`), and `AgyFamily::fetch_quota` (`FetchOutcome::Skipped(SkipReason::Test)`) never spawn host processes under `cfg!(test)`; `ClaudeFamily::fetch_quota` (`fetch_claude_oauth_usage_outcome`) checks `SkipReason::NoCredentials` before `cfg!(test)`. AGY fetch failures format `AccountUsage.native` via `format_agy_unavailable_native` (`redact_secrets`).

## Account isolation modes

`settings/account_isolation.rs` builds the bwrap prefix policy from `Option<ConfigMountKind>`. `HarnessSettings.account_isolation` defaults to `dotfiles`; `strict` is opt-in. With `B0 = --die-with-parent --unshare-pid --bind / / --dev-bind /dev /dev --proc /proc`, `R = root`, `Hm = home`, `Cfg = Hm` or `Hm/<sub>` (`C = Hm/codex` for ChatGPT), `U = user_home`:

| `ConfigMountKind` | `dotfiles` (default) | `strict` |
|---|---|---|
| `None` (host) | direct (`None`) | direct if `!has_accounts`, else `B0 --tmpfs R` |
| `EnvDir { home_subdir: None, host_dotdir }` (`claude`) | direct (`None`) | `B0 --tmpfs R --bind Hm Hm --tmpfs U/<host_dotdir>` |
| `BindOverHostDotdir { host_dotdir }` (`agy`) | `B0 --bind Hm U/<host_dotdir>` | `B0 --tmpfs R --bind Hm U/<host_dotdir>` |
| `EnvDir { home_subdir: Some(sub), host_dotdir }` (`chatgpt`) | direct (`None`) | `B0 --tmpfs R --bind Cfg Cfg --tmpfs U/<host_dotdir>` |

- Wrapped rows fail closed when bwrap or a required path (`R`, `Hm`, `U`) is missing or not UTF-8; direct rows need no bwrap.
- Native-tool risk: `dotfiles` has no `--tmpfs R` mask, so agent built-in tools running as the same OS user can read other profiles. `strict` restores the mask and masks host dotdirs (`U/<host_dotdir>`, e.g. `~/.claude`, `~/.codex`).
- `WorkspaceGuard::check_scope` (hard-deny `<data>/accounts`) and the core shell sandbox are unchanged.

### Mandatory Codex confinement (bug 007)
Every local `BackendPreset::Codex` launch (direct or pooled, named or unnamed, either isolation mode, outside-workspace regardless) is wrapped by `backends::codex::confine_codex` inside `acp::account_launch`, after account selection and before spawn. It starts from an empty bwrap root (never the `--bind / /` B0), binds the workspace read-only (read-write only for `auto-all`), masks the shared secret policy, and clears the inherited environment. Codex therefore bypasses the warm process pool.

## Launch
`plan_account_launch` / `plan_account_launch_with_store` unify local and remote selection, quota-cache refresh and command wrapping; `validate_pinned_account` validates a pinned name/family/enabled without leasing (for the remote handshake). `launch_plan`/`login_plan`/`check` build and run per-family commands from `family_for(backend)`; named launches scrub `all_named_env_remove()` (checked equal to `NAMED_ENV_REMOVE`).
