<!-- synced_at: 76b981e -->
# S7b — Dynamic system prompts: inventory and plan

Read-only audit of all hardcoded LLM system prompts, directives, envelopes, and tool-schema descriptions across the 10-crate workspace + `src/` on branch `redesign`, plus an implementation plan for S7b (`todo/açık/repo-omurga-redesign.md:111`).

## 1. Authoritative registries already in the codebase

| Registry / Constant | Location | Owns |
|---|---|---|
| `CORE_WORKSPACE_TOOLS`, `workspace_tool_names`, `remote_workspace_tools`, `Toolset` | `crates/harness-core/src/tools/{workspace.rs:601,toolset.rs:87}` | Canonical workspace tools (`ls`, `read`, `edit`, `shell`, `search`), surfaces (`LocalMcp`, `Cli`, `FleetWorker`, `Acp`), `worker_*` proxy specs |
| `AGENT_TOOL_DESCRIPTORS`, `HARNESS_TOOL_NAMES`, `EXTRA_TOOL_NAMES` | `crates/harness-agent/src/tools/descriptor.rs:57-82` | Default (`subagent`, `fleet`) + 11 opt-in extras (`scope_request`, `design_review`, `design_edit`, `skill_read`, `container_run`, `web_search`, `web_fetch`, `browser`, `telegram_reply`, `knowledge`, `inbox`) |
| `SubagentAction::ALL` | `crates/harness-agent/src/tools/subagent/action.rs:18-30` | 11 subagent actions (`run`..`primer`) + descriptions |
| `SUBAGENT_ROLES`, `CONFIGURABLE_ROLE_CANDIDATES`, `ROLE_BACKENDS` | `crates/harness-agent/src/settings.rs:279-287` | Roles (`coder`, `designer`, `fast`, `advisor`, `research`, `custom`; `main` in candidates), primary backends (`agy`, `claude`, `opencode`, `codex`) |
| `KNOWN_REASONING_LEVELS`, `ScopeKind` | `crates/harness-agent/src/tools/{roles.rs:27,scope.rs:42}` | Reasoning tokens; scope request kinds (`read`, `write`, `exec`, `browser`) |
| `ADMIN_MCP_SERVER_NAME`, `ADMIN_TOOL_NAMES`, `ASK_HUMAN_TOOL_NAME`, `TELEGRAM_TOOL_NAME`, `INBOX_TOOL_NAME` | `crates/server/src/admin/tools.rs:8-12` | Admin MCP server name and base/optional tool names (to be unified by S7) |
| `MAIN_TOOL_NAMES`, `main_tool_names()` | `crates/server/src/main_agent/tools.rs:97-123` | 15 static Main tools + descriptor-derived `worker_*` proxies |
| `PROTECTED_PATH_PATTERNS` | `crates/server/src/bugs/policy.rs:22-41` | 18 hard-denied security path patterns for bug autofix |
| `CANONICAL_REPORT_KEYS`, `ReportStatus` | `crates/workflow-core/src/direct.rs:10-16,56-61` | Direct handoff JSON report keys and status enum |

## 2. Prompt & directive inventory

### 2.1 System directives, role prompts, and workflow instructions

| ID / Const / Fn | File:line | Receiver | Hand-written facts (can drift) | Source of truth | Currently stale? (proof) | Guarding test(s) |
|---|---|---|---|---|---|---|
| `MAIN_DIRECTIVE` | `crates/server/src/main_agent/mod.rs:141-155` | Main Agent | MCP name `mini-harness-admin`; 14 static tool names; `worker_read`; 5 roles (`fast`..`research`); external CLI `-p` ban list | `ADMIN_MCP_SERVER_NAME`, `main_tool_names()` (`main_agent/tools.rs:118`), `remote_workspace_tools()`, `SUBAGENT_ROLES`, `EXTERNAL_CLI_AGENT_POLICY` | **STALE**: lists 14 tools, omits `inbox` (in `MAIN_TOOL_NAMES`, `main_agent/tools.rs:112`) | `main_directive_enforces_delegation_and_bash_p_policy` (`mod.rs:2759`, needle list) |
| `FULL_AUTO_DIRECTIVE` | `crates/server/src/main_agent/mod.rs:157-161` | Main Agent | Mode name `Full-auto`, tool name `ask_human` | `MainApprovalMode::FullAuto`, `ASK_HUMAN_TOOL_NAME` | OK | `full_auto_requires_admin_...` (`mod.rs:2503`) |
| `apply_full_auto_handoff_directive` | `crates/server/src/main_agent/workflow.rs:1552-1561` | Project Middle Manager | Wraps `FULL_AUTO_DIRECTIVE`; hand-names `open_questions` & `blocked` | `FULL_AUTO_DIRECTIVE`, `CANONICAL_REPORT_KEYS`, `ReportStatus::Blocked` | OK | `full_auto_handoff_directive_present_only_in_full_auto` (`workflow.rs:3008`) |
| `MainAgentHub::preamble` | `crates/server/src/main_agent/mod.rs:1110-1133` | Main Agent (turn 1) | Composes `MAIN_DIRECTIVE` + `<data source="memory">` + `<data source="earlier-conversation">` + `render_index` | `MAIN_DIRECTIVE`, `skills::render_index` | Inherits `MAIN_DIRECTIVE` staleness | `mod.rs:2476` |
| `ADMIN_SYSTEM_DIRECTIVE` | `crates/server/src/admin/agent.rs:80` (used `session.rs:679`) | Ordinary / TG Admin Agent | MCP name `mini-harness-admin`; tool list `(admin_tokens, admin_connections, fleet)` | `ADMIN_MCP_SERVER_NAME`, active `admin_tool_schemas_with_opts` (`admin/tools.rs:34,138,172,177`) | **STALE**: unconditionally omits `inbox` (`admin/tools.rs:172`), plus omits `ask_human` (`opts.with_ask_human`) & `telegram` when enabled | None |
| `PROJECT_MANAGER_DIRECTIVE` / `wrap_project_prompt` | `crates/server/src/telegram/project_route.rs:129-141` | Project Middle Manager (TG direct) | `subagent`, 5 roles, `resume_session`, 5-hour quota, external CLI `-p` ban list | `MANAGER_DIRECTIVE` (`roles.rs:587`), `EXTERNAL_CLI_AGENT_POLICY` (`roles.rs:584`), `SUBAGENT_ROLES` | **DUPLICATED** (drift risk vs `roles.rs:587` & `direct.rs:18`) | `wrap_project_prompt_includes_orchestration_and_bash_p_rules_outside_data` (`project_route.rs:477`) |
| `AutoFixPrompt::build` | `crates/server/src/bugs/autofix.rs:42-93` | Bug autofix Middle Manager | 16 protected subsystem names in prose (`L82-84`), cargo gate commands | `PROTECTED_PATH_PATTERNS` (`bugs/policy.rs:22-41`, 18 patterns) | **DRIFT RISK**: prose summary duplicated from `PROTECTED_PATH_PATTERNS` | `autofix.rs:377` (escaping/redaction only; no pattern sync) |
| `AUDIO_READER_RULES` / `audio_reader_prompt` / image prompt / `unsupported_note` / `silent_video_note` | `crates/server/src/telegram/media.rs:475-546,622-624` | `telegram.media_reader` oneshot LLM / Main Agent | Sentinels `[NO_SPEECH]`, `[UNINTELLIGIBLE]`; config key `telegram.media_reader.{key}` | Shared sentinel consts matched in `no_speech_note` (`media.rs:522`) | OK | `media.rs:1203,1216` |
| `deliver_update_notification` / `deliver_restart_trigger` | `crates/server/src/update/pending.rs:651,721-738,776-783` | Main Agent | `<data source="update_completed">` / `server_restarted` notes | Static envelope | OK | None |
| `format_knowledge_data_block` / `page_block` | `crates/server/src/knowledge/sanitize.rs:347,367` | Main Agent / KB callers | `<data source="knowledge">` wrapper | Static envelope | OK | `sanitize.rs:526,656` |
| `STRICT_TOOLS_DIRECTIVE` & `strict_tools_directive()` | `crates/harness-agent/src/acp/mod.rs:42-67` (used `L1656-1661`) | Strict-mode ACP session (turn 1) | Tool list `ls, read, edit, shell, search, subagent`; MCP server name `mini-harness`; inline CLI `-p` ban list (`L42,58`) | `HARNESS_MCP_SERVER_NAME`, `HARNESS_TOOL_NAMES`, `self.extra_tools`, `EXTERNAL_CLI_AGENT_POLICY` | **STALE**: when `allowed_tools` is `None` (default), omits `fleet` (`HARNESS_TOOL_NAMES`) AND ignores all attached `self.extra_tools` (`L1656`) | `strict_tools_directive_adapts_to_allowed_tools` (`acp/mod.rs:2749`) |
| Remote workspace notice | `crates/harness-agent/src/acp/mod.rs:1677-1679` | Remote-bridged ACP session | Tool list `(ls, read, edit, shell, search, subagent)` | `HARNESS_TOOL_NAMES` + active `extra_tools` | **STALE**: omits `fleet` and any attached `extra_tools` | None |
| `INTERACTIVE_PROGRESS_DIRECTIVE`, `PLAN_MODE_DIRECTIVE`, `PLAN_MODE_ENDED_NOTE`, `FORK_BASE_PROMPT` | `crates/harness-agent/src/acp/mod.rs:70,85,87,127` | Interactive / plan / fork ACP sessions | Behavioral cadence (`~5` tool calls), plan/fork wording | Constant templates (no registry facts) | OK | `acp/mod.rs` tests |
| `EXTERNAL_CLI_AGENT_POLICY` | `crates/harness-agent/src/tools/roles.rs:584` | Shared policy constant | CLI commands (`agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p`), `subagent` | S8 `BackendCatalog` CLI commands + `HARNESS_TOOL_NAMES` | **DUPLICATED** across 6 sites (`acp/mod.rs:42,58`, `roles.rs:584,590`, `main_agent/mod.rs:151`, `project_route.rs:133`, `direct.rs:22`) | Needle tests in `roles.rs`, `acp/mod.rs`, `main_agent/mod.rs`, `project_route.rs` |
| `MANAGER_DIRECTIVE` | `crates/harness-agent/src/tools/roles.rs:587` (`role_directive` `L596`) | `designer` / `manager` subagent | `subagent`, 5 roles (`fast`..`research`), `resume_session`, CLI `-p` ban | `SUBAGENT_ROLES` (excl. `custom`), `EXTERNAL_CLI_AGENT_POLICY` | **DUPLICATED** vs `PROJECT_MANAGER_DIRECTIVE` & `ORCHESTRATION_INSTRUCTIONS` | `roles.rs:1308,2217-2230` (needle list) |
| `ADVISOR_DIRECTIVE` | `crates/harness-agent/src/tools/roles.rs:590` | `advisor` subagent | CLI `-p` ban (`agy -p`, `claude -p`, `codex -p`) | `EXTERNAL_CLI_AGENT_POLICY` | **DRIFTED**: omits `codex exec` and `mini_harness -p` present in `EXTERNAL_CLI_AGENT_POLICY` | `roles.rs:2231-2235` |
| `RESEARCH_DIRECTIVE` | `crates/harness-agent/src/tools/roles.rs:593` | `research` subagent | `web_search`, `web_fetch`, `browser`, `scope_request(kind="browser", ...)`, `record_clip` | `WEB_SEARCH_TOOL`, `WEB_FETCH_TOOL`, `BROWSER_TOOL`, `SCOPE_REQUEST_TOOL`, `ScopeKind::Browser` | OK (hardcoded) | `roles.rs:1320` |
| `ADVISOR_PROMPT_PREFIX` + trailing `[Advisor limits]` / `[Working directory]` | `crates/harness-agent/src/tools/subagent/{args.rs:10,prepare.rs:346,357}` | Advisor-enabled subagent | `subagent(action="advise", prompt="...")` | `SubagentAction::Advise.as_str()` | OK (prefix cache-safe: dynamic limits trail) | `advisor_prompt_prefix_is_constant_and_dynamic_parts_trail` (`subagent/tests.rs:683`) |
| `skills::render::HEADER` & `UNTRUSTED_NOTE` | `crates/harness-agent/src/skills/{render.rs:7,discover.rs:385}` | ACP / Main Agent sessions | Tool name `skill_read{id}` | `SKILL_READ_TOOL` (`descriptor.rs:94`) | OK (hardcoded) | `skills::tests` |
| `build_compact_prompt` & `format_compacted_replay_context` | `crates/harness-agent/src/settings.rs:1162-1194` | Ephemeral `/compact` summarizer & resumed session | Structural 5-point summary template | Static template | OK | `settings.rs:1638` |
| `HistoryStore::format_replay_context` & `build_checkpoint_summary` | `crates/harness-agent/src/history.rs:12,476,504,851` | Resumed / compacted ACP sessions | `subagent resume_session="<id>"`, `[checkpoint]` prefix | Static + `CHECKPOINT_PREFIX` | OK | `history.rs:1177+` |
| `ORCHESTRATION_INSTRUCTIONS` | `crates/workflow-core/src/direct.rs:18-23` | Direct handoff Middle Manager | `subagent`, 5 roles, `resume_session`, CLI `-p` ban | Caller-injected params (workflow-core has zero internal deps) | **DUPLICATED** vs `MANAGER_DIRECTIVE` & `PROJECT_MANAGER_DIRECTIVE` | `direct.rs:781` |
| `REPORT_INSTRUCTIONS` & `human_reply` | `crates/workflow-core/src/direct.rs:25-41,490` | Direct handoff Middle Manager | JSON keys (`status`..`open_questions`), `ReportStatus` values, ```handoff_report fence | `CANONICAL_REPORT_KEYS` (`L10-16`), `ReportStatus` (`L56-61`) | OK (can generate inside `workflow-core`) | `direct.rs:781,854` |
| `design_loop::review_prompt` & `chair_prompt` | `crates/workflow-core/src/design_loop/state.rs:121-204` | Design Panelist & Chair LLMs | Tools `design_review`/`design_edit`, fences, `60%` check threshold, round-1 rule, dispositions (`accepted\|rejected\|needs_human`) | Caller-injected `DesignPromptConfig` (defaults to current consts; wired from `DESIGN_REVIEW_TOOL`/`DESIGN_EDIT_TOOL`) | OK (decoupled from `harness-core`) | `design_loop/tests.rs:1257,1296` |
| `format_steer_injection` / `format_inbox_tool_output` | `crates/harness-core/src/inbox.rs:529-551` | Any inbox-attached LLM | `<queued_messages>` envelope | Static envelope | OK | `inbox.rs:693` |
| Worker checkpoint wrapper | `crates/worker/src/fleet/worker/fleet_task.rs:744-748` | Worker ACP session | Checkpoint untrusted-data instruction | `harness_agent::history::format_checkpoint_data_block` | OK | None |
| Worker advisor prompt | `crates/worker/src/fleet/worker/fleet_task.rs:752-757` | Worker ACP session | Duplicates `[Advisor enabled]`, hardcodes `subagent(action="advise", ...)`, puts `up to {} calls` **in prefix** | `harness_agent` advisor prompt builder (`ADVISOR_PROMPT_PREFIX`) | **STALE / CACHE BUG**: duplicates prefix & breaks prompt-prefix caching by putting `max_calls` before `task_prompt` | None |
| `AGENT_HELP_INTRO` & `AGENT_HELP_REST` | `src/agent_help.rs:39-207` | AI CLI callers (`-h agent`) | Already injects `SubagentAction::ALL` + `workspace_tool_names`. Hand-writes `--role` (`L89`), `--backend` (`L91`), Codex models (`L110`), MCP tools (`L135`), `--toolset` (`L139`), `role` list (`L177`) | `SUBAGENT_ROLES`, `CONFIGURABLE_ROLE_CANDIDATES`, `HARNESS_TOOL_NAMES`, `EXTRA_TOOL_NAMES`, `Toolset`, S8 `BackendCatalog` | **STALE**: `L89` & `L177` omit `advisor` (`L177` omits `main`); `L135` omits `fleet` + 7 of 11 `EXTRA_TOOL_NAMES`; `L91` omits `*-acp` aliases | `agent_help.rs:235-321` (workspace tools & `SubagentAction` only) |

*(Non-LLM UI help strings noted for completeness: `crates/client/src/repl.rs:61` `SUBAGENT_USAGE` hardcodes roles; `crates/client/src/nvim_bridge/slash.rs:444` & `crates/repl-core/src/slash.rs:119,133,351` are human UI text. `crates/worker-lite` and `crates/harness-diag` contain zero LLM prompts.)*

### 2.2 Tool JSON schema descriptions containing hand-written registries

| Schema / Struct | File:line | Hand-written facts | Source of truth | Stale? (proof) | Guarding test |
|---|---|---|---|---|---|
| `admin_tool_schemas_with_opts` (`fleet` tool) | `crates/server/src/admin/tools.rs:84,96,125,131` | `tool_name` examples `('ls', 'read', 'edit', 'shell', 'search', etc.)`, actions, defaults `30000`/`1800s`/`64` | `remote_workspace_tools()` / `workspace_tool_names(FleetWorker)`, S7 `ServerOpDescriptor` | OK (hand-written) | `tools.rs:574,580` |
| `telegram_tool_schema` | `crates/server/src/admin/tools.rs:177-206` (reused `main_agent/tools.rs:381`) | Action enum (`5` actions), approval claim "`set_commands`, `force_sync_commands` and `notify` need Admin approval" | S7 per-profile `ServerOpDescriptor` | **STALE/MISMATCH**: in Main Agent, `telegram.notify` is autonomous (`main_agent/tools.rs:621-627`, `s7-server-op-registry.md:74`), and `is_telegram_read_action` (`admin/tools.rs:212`) accepts `"list"` omitted from schema | None |
| `main_tool_schemas` (`provision`, `project`, `handoff`, `knowledge`, `bug_report`, `schedule`, `diagnostics`, etc.) | `crates/server/src/main_agent/tools.rs:195-385` | Action enums, limits (`4 KiB`/`64 KiB`, `maxItems: 64`, `delay_secs`), wiki doc paths | S7 `ServerOpDescriptor` + `worker_proxy_schemas()` (already dynamic at `L133-178`) | OK (S7 target) | `tools.rs:2169,2193,2253,2355` |
| `subagent_schema` & `SubagentArgs` | `crates/harness-agent/src/tools/{schemas.rs:6-30,subagent/args.rs:34-153}` | `action` already uses `SubagentAction::ALL`; top description + `backend`/`role`/`model`/`reasoning`/`permission`/`mode`/`advisor_role`/`timeout_ms`/`account_policy` hand-listed | `SUBAGENT_ROLES`, `ROLE_BACKENDS`, `KNOWN_REASONING_LEVELS`, `DEFAULT_TIMEOUT_MS`, S8 `BackendCatalog` | **MINOR**: `advisor_role` (`args.rs:120`) lists `'advisor', 'coder', 'designer', 'fast'` (omits `research`) | `migrated_schemas_match_original_mcp_contracts` (`schemas.rs:43`, `schema_parity.json`) |
| Extra agent tool schemas (`browser`, `scope`, `fleet`, `knowledge`, `inbox`, `design`, `container`, `web`, `skills`) | `crates/harness-agent/src/tools/{browser.rs:50,scope.rs:42,fleet.rs:23,knowledge.rs:47,inbox.rs:77,design.rs:139,container.rs:46,web.rs:21}`, `skills/tool.rs:18` | `browser.rs:50` hardcodes `scope_request(kind="browser")`; `scope.rs:42` hardcodes `600s`; `fleet.rs:23` hardcodes actions & `64` | `SCOPE_REQUEST_TOOL`, `ScopeKind`, `DEFAULT_SCOPE_TTL_SECS` | OK | `schemas.rs:43` (`schema_parity.json`) |
| Workspace `ToolMeta.summary` + `schemars` docstrings | `crates/harness-core/src/tools/workspace.rs:601-670` | Per-tool limits (`read` 2000 lines, `shell` 30s / 20 KiB) | Co-located `Args` structs & consts | OK | `workspace/tests.rs` |

## 3. Redesign plan (S7b)

### 3.1 Proposed small API & prompt-prefix caching

No new templating crate is needed. Mirror `src/agent_help.rs:39-60` with a tiny, pure helper plus typed per-prompt builders:

```rust
// crates/harness-core/src/prompts.rs (zero new deps, ~25 LOC)
pub fn render_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_owned();
    for &(key, val) in vars {
        let needle = format!("{{{key}}}");
        debug_assert!(out.contains(&needle), "unused template var: {key}");
        out = out.replace(&needle, val);
    }
    out
}
```

Each owning crate exposes a `prompts` module with typed input structs / pure render functions (e.g. `server::prompts::main_directive()`, `server::prompts::admin_directive(opts, has_telegram)`, `harness_agent::prompts::strict_tools_directive(allowed, extras)`, `harness_agent::prompts::advisor_prompt(task, max_calls, backend, model)`).

**Prompt-prefix caching invariants (C10 / C14 / C15):**
1. **Build once per session** (or `OnceLock<String>` for config-invariant directives like `main_directive()`, `manager_directive()`, `research_directive()`).
2. **Deterministic ordering only:** always iterate canonical slice registries (`MAIN_TOOL_NAMES`, `HARNESS_TOOL_NAMES`, `EXTRA_TOOL_NAMES`, `SUBAGENT_ROLES`, `SubagentAction::ALL`, `PROTECTED_PATH_PATTERNS`) in declaration order or sorted `BTreeSet` — never `HashMap`/`HashSet`.
3. **Zero volatile data in prefixes:** no timestamps, UUIDs, request IDs, or random tokens anywhere before the task/memory payload.
4. **Dynamic details trail the task:** preserve the `prepare.rs:346` rule (`ADVISOR_PROMPT_PREFIX` → task → `[Advisor limits] ...`) and migrate `worker/fleet_task.rs:754` to the same layout so worker runs share the prefix cache.
5. **LF-only normalization** (`\n`, no `\r\n`) to keep prefixes byte-identical across platforms.

### 3.2 Crate ownership & dependency boundaries

| Crate | Dependency boundary | Prompt templates owned |
|---|---|---|
| `harness-core` | No ACP/UI/agent deps; shared by all crates incl. `worker-lite` | `render_template` helper; `inbox` envelopes; `workspace` tool `ToolMeta` |
| `workflow-core` | **Zero I/O, zero internal crate deps** (`ring`, `serde`, `serde_json` only) | `direct` orchestration/report templates (accept `OrchestrationPromptParams` from caller; derive report keys/statuses internally from `CANONICAL_REPORT_KEYS` + `ReportStatus::ALL`); `design_loop` prompts (accept `DesignPromptConfig { review_tool, edit_tool, min_coverage_pct }` with current literals as defaults) |
| `harness-agent` | Depends on `harness-core`; **never** depended on by `worker-lite` | `strict_tools_directive`, remote workspace notice, `external_cli_agent_policy()`, `role_directive()` (`manager`, `advisor`, `research`), `advisor_prompt()` (constant prefix + trailing limits), `skills::render::HEADER`, `history` replay/checkpoint, `settings` compact prompt, agent MCP schemas |
| `worker` | Must compile with `--no-default-features` (no `acp`/`harness-agent`); `worker-lite` uses `default-features = false` | Under `#[cfg(feature = "acp")]`, `fleet_task.rs` calls `harness_agent::prompts::advisor_prompt(...)` (no duplicated prompt strings in `worker`) |
| `server` | Depends on `harness-core`, `harness-agent`, `workflow-core` | `main_directive()`, `admin_directive(opts, has_telegram)`, `full_auto_directive()`, `full_auto_handoff_directive()`, `project_manager_directive()` (composes `harness_agent` manager directive + `<data>` rule), `AutoFixPrompt::build()` (from `PROTECTED_PATH_PATTERNS`), `telegram/media.rs` sentinel-backed prompts, server MCP schemas |
| `src/` (`mini_harness`) | Root CLI binary | `src/agent_help.rs` extending its existing registry-injection pattern to roles, extra tools, toolsets, and (post-S8) backends |

### 3.3 Replacement tests (registry parity instead of brittle needle lists)

Replace hardcoded needle arrays (`main_agent/mod.rs:2759`, `roles.rs:2217-2235`, `project_route.rs:477`, `direct.rs:781`) with four structural test patterns:
1. **Completeness (`registry ⊆ rendered`)**: iterate the real registry (`main_tool_names()`, active `admin_tool_names(opts)`, `HARNESS_TOOL_NAMES` + `extra_tools`, `SUBAGENT_ROLES` minus `custom`, `PROTECTED_PATH_PATTERNS`, `CANONICAL_REPORT_KEYS`, `SubagentAction::ALL`) and assert every entry appears in the rendered prompt.
2. **Soundness (`rendered ⊆ registry`)**: extract the parenthesized/backticked tool or role list from the rendered prompt and assert every listed identifier exists in the authoritative registry (immediately catches removed/renamed entries).
3. **Placeholder & cache-stability checks**: assert no leftover `{var}` placeholders; assert identical configs render byte-identically; assert varying trailing inputs (`max_calls`, `backend/model`, `cwd`) leave the leading prefix byte-identical (generalizing `subagent/tests.rs:683`).
4. **Schema parity**: keep `schema_parity.json` (`schemas.rs:43`) updated only for intentional fixes, and pair S7 `ServerOpDescriptor` tests with bidirectional checks between schema action enums, descriptions, and dispatchers.

### 3.4 Ordered coder slices (1–3 files each, disjoint sets)

#### Can land BEFORE S7 & S8
1. **Slice 1 — Core helper + Server Main/Admin directives** *(3 files)*: `crates/harness-core/src/prompts.rs` (new, exported in `lib.rs`), `crates/server/src/main_agent/mod.rs`, `crates/server/src/admin/agent.rs` (+ `admin/agent/session.rs` call site). Render `MAIN_DIRECTIVE` from `main_tool_names()` + `ADMIN_MCP_SERVER_NAME` (fixes missing `inbox`) and `ADMIN_SYSTEM_DIRECTIVE` from active Admin MCP tools (`inbox`, optional `ask_human`, optional `telegram`). Replace needle test with parity test.
2. **Slice 2 — `harness-agent` strict tools, roles & advisor prompts** *(3 files)*: `crates/harness-agent/src/acp/mod.rs`, `crates/harness-agent/src/tools/roles.rs`, `crates/harness-agent/src/tools/subagent/{args.rs,prepare.rs}`. Derive `strict_tools_directive` & remote workspace notice from `HARNESS_TOOL_NAMES` + `self.extra_tools` (fixes missing `fleet` & extras when `allowed_tools` is `None`); unify `EXTERNAL_CLI_AGENT_POLICY` across `acp/mod.rs` and `roles.rs` (fixes `ADVISOR_DIRECTIVE` drift); parameterize `MANAGER_DIRECTIVE`, `RESEARCH_DIRECTIVE`, and `ADVISOR_PROMPT_PREFIX` from `SUBAGENT_ROLES`, `EXTRA_TOOL_NAMES`, `ScopeKind`, and `SubagentAction::Advise`.
3. **Slice 3 — Worker, Telegram & Autofix deduplication** *(3 files)*: `crates/worker/src/fleet/worker/fleet_task.rs`, `crates/server/src/telegram/project_route.rs`, `crates/server/src/bugs/autofix.rs`. Reuse `harness_agent` advisor prompt helper in `fleet_task.rs` (fixes prefix-cache bug); compose `PROJECT_MANAGER_DIRECTIVE` from `harness_agent`'s manager directive; render `PROTECTED_PATH_PATTERNS` directly in `AutoFixPrompt::build`.
4. **Slice 4 — `workflow-core` parameterized builders** *(3 files)*: `crates/workflow-core/src/direct.rs`, `crates/workflow-core/src/design_loop/state.rs`, `crates/server/src/main_agent/workflow.rs`. Generate `REPORT_INSTRUCTIONS` from `CANONICAL_REPORT_KEYS` + `ReportStatus::ALL`; inject `OrchestrationPromptParams` and `DesignPromptConfig` (tool names + coverage %) from callers while preserving `workflow-core`'s zero internal dependencies.
5. **Slice 5 — `src/agent_help.rs`, skills & media sentinels** *(3 files)*: `src/agent_help.rs`, `crates/harness-agent/src/skills/render.rs`, `crates/server/src/telegram/media.rs`. Inject `SUBAGENT_ROLES`, `CONFIGURABLE_ROLE_CANDIDATES`, `HARNESS_TOOL_NAMES`, `EXTRA_TOOL_NAMES`, and `Toolset` names into `agent_help.rs` (fixes missing `advisor`, `fleet`, and 7 extra tools); use `SKILL_READ_TOOL` in `skills/render.rs`; share `[NO_SPEECH]`/`[UNINTELLIGIBLE]` consts in `media.rs`.

#### Depends on S7 (`docs/research/s7-server-op-registry.md`)
6. **Slice 6 — Server op registry → directives & MCP schemas** *(2 files)*: `crates/server/src/admin/tools.rs`, `crates/server/src/main_agent/tools.rs`. Derive `MAIN_DIRECTIVE` / `ADMIN_SYSTEM_DIRECTIVE` tool inventories, `fleet` tool-name examples (`remote_workspace_tools()`), profile-accurate `telegram` approval text (fixing the Main `notify` mismatch and `list` alias omission), and all Main/Admin schema action enums/descriptions directly from S7 `ServerOpDescriptor` (`s7-server-op-registry.md` §4.6).

#### Depends on S8 (Backend catalog)
7. **Slice 7 — Backend catalog → CLI policy, `subagent` schemas & `-h agent`** *(3 files)*: `crates/harness-agent/src/tools/schemas.rs`, `crates/harness-agent/src/tools/subagent/args.rs`, `src/agent_help.rs` (+ `roles.rs` CLI list). Derive `EXTERNAL_CLI_AGENT_POLICY` backend CLI list, `SubagentArgs` backend/alias/model/reasoning descriptions (and verify `advisor_role`), and `agent_help.rs` `--backend` aliases & Codex default models from S8 `BackendCatalog`.

### 3.5 Quick wins that can be fixed immediately (pre-S7)

1. **`MAIN_DIRECTIVE` missing `inbox`** (`crates/server/src/main_agent/mod.rs:143` vs `main_agent/tools.rs:112`): render tool list from `main_tool_names()`.
2. **`ADMIN_SYSTEM_DIRECTIVE` missing `inbox`, `ask_human`, `telegram`** (`crates/server/src/admin/agent.rs:80` vs `admin/tools.rs:138,172,177`): build from active Admin MCP options.
3. **`STRICT_TOOLS_DIRECTIVE` & remote workspace notice missing `fleet` & `extra_tools`** (`crates/harness-agent/src/acp/mod.rs:42,1656,1678`): format from `HARNESS_TOOL_NAMES` + `self.extra_tools` even when `allowed_tools` is `None`.
4. **Worker advisor prompt breaks prefix caching** (`crates/worker/src/fleet/worker/fleet_task.rs:754`): move `max_calls` to trailing `[Advisor limits]` line by sharing `harness_agent`'s advisor prompt builder.
5. **`src/agent_help.rs` missing `advisor`, `fleet`, and 7 extra tools** (`src/agent_help.rs:89,135,177`): inject from `SUBAGENT_ROLES`, `CONFIGURABLE_ROLE_CANDIDATES`, `HARNESS_TOOL_NAMES`, `EXTRA_TOOL_NAMES`.
6. **`ADVISOR_DIRECTIVE` missing `codex exec` / `mini_harness -p`** (`crates/harness-agent/src/tools/roles.rs:590`) & **`telegram_tool_schema` approval mismatch in Main** (`crates/server/src/admin/tools.rs:180` vs `main_agent/tools.rs:621`): unify CLI policy const now; split Main vs Admin `telegram` approval note (or land with S7).
