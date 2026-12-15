<!-- synced_at: 78bebd8 -->
# Luna Judge — Design Consultation (2026-12-15)

Read-only consultation for `todo/fikir/luna-judge-katmani.md`. Each designer ran as a middle manager with 4–5 `fast` subagents scanning disjoint parts of the repo (`auto-read`, no edits, no cargo/git). Raw reports below; the synthesis lives in the todo file.

## Neon (agy gemini-4-neon)

### 1. New Call Sites (Ranked by Value)

1. **Handoff completion triage (`report_completion`)** — [workflow.rs:1212-1237](crates/server/src/main_agent/workflow.rs#L1212-L1237)
   - *Now:* Every finished handoff starts a full Main Agent LLM turn just to summarize `handoff.outcome`.
   - *Pre-filter:* Only clean `done` handoffs with no pending `asks`.
   - *Judge Q / Schema:* "Does Main Agent need to act, or can we relay a 1-line summary?" `{needs_main_turn: bool, summary: String}` (`≤200` chars).
   - *Fallback:* `needs_main_turn: true` (current full turn).
   - *Risk:* Untrusted `outcome` in `<data>`; worst case is a noisy summary or normal Main turn. High savings.

2. **Skill index relevance ranking** — [render.rs:13-48](crates/harness-agent/src/skills/render.rs#L13-L48)
   - *Now:* Exact ASCII word-split trigger match misses Turkish/inflected prompts (`redeployment` misses `deploy`, `:83`) and truncates at `MAX_INDEX_BYTES = 4 KiB` (`:40`).
   - *Pre-filter:* Index truncated or `>8` skills with 0 deterministic trigger hits.
   - *Schema:* `{relevant_ids: Vec<String>}` (max 3, validated against existing IDs).
   - *Fallback:* Deterministic order. *Security:* Only reorders/annotates `[suggested]`; never loads bodies or grants tools/scope.

3. **Semantic bug deduplication** — [store.rs:239](crates/server/src/bugs/store.rs#L239), [store.rs:714](crates/server/src/bugs/store.rs#L714)
   - *Now:* `compute_fingerprint` misses rephrased duplicates of open bugs, spawning duplicate GitHub issues/autofix attempts.
   - *Pre-filter:* Fingerprint miss + ≥1 open bug in the same `component`.
   - *Schema:* `{duplicate_of: Option<String>, high_confidence: bool}`.
   - *Fallback:* `None` (create new bug). *Security:* Attach as an advisory "possible duplicate" note (never silently drop a report) to prevent injection from hiding bugs.

4. **Ambiguous error-class fallback** — [error.rs:273](crates/harness-core/src/error.rs#L273)
   - *Now:* `classify_error_text` returns `Unknown` when stderr misses regex tables.
   - *Pre-filter:* Only on `Unknown` with non-empty stderr. *Schema:* `{transient: bool, reason: String}` (retry hint only; **never** auth/quota). *Fallback:* `false`.

5. **Advisory shell-risk badge** — [shell_chain.rs:454](crates/harness-core/src/tools/shell_chain.rs#L454)
   - *Pre-filter:* Only when policy already requires human approval (`Ask`). *Schema:* `{risk: "low"|"med"|"high", note: String}`. *Fallback:* no badge. Strictly advisory; never weakens policy.

6. **Design-loop UX annotations (via Sans-IO `Effect`)** — [state.rs:656](crates/workflow-core/src/design_loop/state.rs#L656), [state.rs:961-985](crates/workflow-core/src/design_loop/state.rs#L961-L985)
   - One-line "No consensus" blocker summary (`:656`) and advisory `suspect_misclassified` hint on evidence-less `Blocking` issues (`:970`, never auto-downgrading). *Fallback:* existing string / `false`.

7. **Queued-prompt stale hint** — [api.rs:153-155](crates/repl-core/src/api.rs#L153-L155)
   - After a turn completes with queued prompts, `{already_answered: bool}` adds a UI badge only; never auto-drops.

**Explicitly Rejected**
- **Design-loop gates/repair** ([convergence.rs:9-42,81-99](crates/workflow-core/src/design_loop/convergence.rs#L9-L42), [state.rs:884-924](crates/workflow-core/src/design_loop/state.rs#L884-L924), [parse.rs:57-87](crates/workflow-core/src/design_loop/parse.rs#L57-L87)): Judge could fabricate or loosen consensus.
- **Approvals/consent/RBAC/ACL** ([permission_class.rs:244](crates/harness-agent/src/acp/permission_class.rs#L244), [api.rs:157-162](crates/repl-core/src/api.rs#L157-L162), `telegram/acl.rs`, `telegram/agent_approvals.rs`, [desktop_consent.rs:173](crates/worker/src/desktop_consent.rs#L173)).
- **Accounts/quota/scope grants** (`accounts/router.rs`, [usage.rs:1456](crates/harness-agent/src/accounts/usage.rs#L1456), [escalation.rs:39](crates/harness-agent/src/tools/subagent_broker/escalation.rs#L39)).
- **Secret scanning/redaction** ([docs_cli.rs:333-360](src/docs_cli.rs#L333-L360), [tools.rs:58-94](crates/server/src/admin/agent/tools.rs#L58-L94)).
- **Auto-preempt/auto-interrupt** ([tab_methods.rs:87-108](crates/client/src/nvim_bridge/tab_methods.rs#L87-L108), [core.rs:196](crates/repl-core/src/core.rs#L196)): Preemption is a control action; judge may only suggest or offer a button.

---

### 2. Refinements to the Existing 7

- **#4 Telegram status question (priority):**
  - *Hook:* [dispatch.rs:903-927](crates/server/src/telegram/dispatch.rs#L903-L927) → [run_main_prompt:1691-1729](crates/server/src/telegram/dispatch.rs#L1691-L1729), *before* `main.prompt_from_telegram` (`:1730`).
  - *Pre-filter:* `!media::has_media(&msg)`, `prompt.len() <= 160`, no code fences/paths.
  - *Schema:* `{is_status_question: bool, scope: "all"|"current_job"|"named_job", target: Option<String>}`.
  - *Zero-turn reply:* Read [MainAgentHub::status](crates/server/src/main_agent/mod.rs#L1803-L1827) (`busy`, `pending_approvals`, `asks`, `queued`, `queued_items`) + [list_handoffs](crates/server/src/main_agent/workflow.rs#L726) + subagent/watchdog tables; format deterministically through [redact_secrets](crates/harness-core/src/fleet/redact.rs#L31). *Fallback:* `false` → normal Main turn.
- **#5 Task size → role selection (priority):**
  - *Hook:* Async pre-step in [exec.rs:97-105](crates/harness-agent/src/tools/subagent/exec.rs#L97-L105) before sync [select_role](crates/harness-agent/src/tools/subagent/prepare.rs#L172-L211) → [resolve_role_with_eval](crates/harness-agent/src/tools/roles.rs#L821) (`args.rs:36` accepts `None | Some("auto")`).
  - *Schema:* `{size: "small"|"medium"|"large", suggested_role: "fast"|"coder"|"designer"|"research", needs_middle_manager: bool, warn: Option<String>}`.
  - *Fallback:* Caller's role (or default when absent). Explicit role is never overridden—only attaches `RunMeta.note` (`prepare.rs:58-63`).
- **#0 Watchdog / #1 Done-check / #2 Loop:** Hook in [exec.rs:265](crates/harness-agent/src/tools/subagent/exec.rs#L265) event loop; fallbacks: `#0 → ping`, `#1 → skip`, `#2 → no alert` (hard threshold still fires).
- **#3 Urgency:** Hook in [dispatch.rs:1739-1765](crates/server/src/telegram/dispatch.rs#L1739-L1765) (explicit `/steer!` at `:363-375` takes precedence) and [tab_methods.rs:80-108](crates/client/src/nvim_bridge/tab_methods.rs#L80-L108) (note `:106` currently maps `repl/steer` to `Submit`, not `SubmitNow`—verify). Fallback: `queue`.
- **#6 Doc staleness:** Hook at [docs_cli.rs:600-631](src/docs_cli.rs#L600-L631) after `git log` (`:603`); adds warning only; fallback: none.
- **#7 Todo closure:** No CLI exists in `src/`; needs a new `mini_harness todo check` subcommand; suggestion-only.

---

### 3. Architecture & Substrate

- **Crate boundary:** Put pure types + `trait Judge: Send + Sync` (using [BoxCall](crates/harness-core/src/tools/contract.rs#L15), `schemars`, `serde_json`, [redact_secrets](crates/harness-core/src/fleet/redact.rs#L31), and [sanitize_for_boundary](crates/harness-core/src/error.rs#L54-L73)) in **`harness-core`**. Put `AcpJudge` in **`harness-agent`**. `worker` (`--no-default-features`) and `worker-lite` take `Option<Arc<dyn Judge>>` (`None` in `worker-lite`). `workflow-core` stays Sans-IO via an `Effect`.
- **Calling `fast`:** Reuse [OneshotRequest::new](crates/harness-agent/src/oneshot.rs#L54-L66) (`plan_mode: true`, `allow_agent_tools: false`, `toolset: None`, `disable_mcp: true` at `:407-432`) and [role_candidates_for_with_source](crates/harness-agent/src/tools/roles.rs#L1103), **but** (a) use pooled sessions ([connect_pooled](crates/harness-agent/src/acp/mod.rs#L272-L354)) instead of `oneshot.rs:451` cold process spawns, (b) skip synchronous quota refresh ([oneshot.rs:298](crates/harness-agent/src/oneshot.rs#L298)), and (c) use **0 retries** (not `oneshot.rs:508-553`'s retry loop).
- **Structured output:** None of `codex-acp`, `agy`, `claude-agent-acp`, or `opencode` expose native JSON-schema enforcement in `crates/harness-agent/src/backends/*`. Embed the compact `schemars` schema in the prompt, parse JSON locally, validate strictly, and fall back immediately on error.
- **Caching, latency, audit:** In-memory LRU keyed by `(task_id, schema_hash, sha256(redacted_input))` with 30–60s TTL. Hard timeouts: **3s** interactive (`#3`, `#4`, `#5`), **8s** background (`#0`, `#1`, `#2`, `N1`). Audit metadata-only `{task, verdict, fallback_reason, latency_ms, target, input_hash}` to [audit.jsonl](crates/server/src/fleet/audit.rs#L705-L711); surface `⏱ luna:` via a new notice event alongside [prompt.lua:16-30](crates/client/nvim/prompt.lua#L16-L30).

---

### 4. Risks & Flaws in the Current Idea

1. **`codex-acp` / `gpt-6-luna` cold-start trap:** [acp/mod.rs:2166](crates/harness-agent/src/acp/mod.rs#L2166) (`pool_reuse_allowed`) disables pool reuse for confined `codex`, and `gpt-6-luna` is `codex`-only ([codex.rs:42-43](crates/harness-agent/src/backends/codex.rs#L42-L43), [role_catalog.rs:49](crates/harness-agent/src/tools/role_catalog.rs#L49)). Spawning a fresh `codex-acp` per message will routinely miss a 3s budget. Either add a dedicated warm tool-less judge pool or prefer already-pooled `fast` candidates (`claude/haiku`, `agy/flash`).
2. **Recursion & storm risk:** Judge runs must carry an `is_judge_call` flag bypassing `#0/#1/#2/#5` and `DEPTH_ENV`, plus a per-minute circuit breaker (open → instant fallback).
3. **#1 "Done" check overhead/loops:** Running on every turn end adds latency and risks steer ping-pong. Gate strictly on deterministic failure tokens (`exit != 0`, `FAILED`, `error[`) in recent tool outputs, capped at 1 steer/turn.
4. **#4 optional LLM phrasing:** Skip letting Luna rewrite the Telegram status summary in v1; deterministic formatting is instant, cheaper, and cannot hallucinate job state or leak injected titles.
5. **Framing hygiene:** Always use ASCII case-insensitive [escape_data_close](crates/harness-core/src/error.rs#L54) (unlike [inbox.rs:495](crates/harness-core/src/inbox.rs#L495), which only escapes lowercase `</data>`).

## Astra (codex gpt-6.3-astra)

# Luna Judge — design review

Five `fast` subagents completed disjoint repository scans using `auto-read`. I independently checked the recommended hooks against the source. No files were modified, and no Cargo or Git commands were run.

**Recommendation:** prioritize Telegram status classification, task-sizing advice and watchdog diagnostics. Introduce a shared, strictly validated judge runtime before expanding its responsibilities.

## 1. New call sites, ranked

Paths below are relative to `crates/<crate>/src/` unless otherwise indicated.

| Rank | Hook and current behaviour | Judge question and schema | Fallback and risk |
|---|---|---|---|
| **1** | `server/main_agent/workflow.rs:1734–1746` — malformed manager reports always fail. | Is the manager actually requesting human input? `{needs_human:bool}` | Preserve failure, append a fixed diagnostic suggesting review. Rare call. Injection can produce an unnecessary suggestion only. |
| **2** | `workflow-core/design_loop/state.rs:619–649` — stalemate requires identical draft SHA and blocking IDs. Reworded objections escape detection. | Does this objection repeat an unresolved issue? `{repeat_of:index\|null}` | Keep existing convergence rules. Display a possible duplicate in `client/design.rs:640–644`. One call per ambiguous round. Never merge or close issues automatically. |
| **3** | `client/escalation.rs:96–152` — human sees the requested scope and agent-written justification separately. | Does the explanation contradict the actual target or access level? `{mismatch:bool}` | No annotation. Run asynchronously, display a fixed caution only. Never recommend approval, delay rendering or influence the decision path. |
| **4** | `server/knowledge/store.rs:1065–1100` — BM25 ranks knowledge results lexically. | Which of several nearly tied authorized snippets best addresses the query? `{index:int\|null}` | Preserve ranking, highlight a suggested result only. One call per ambiguous search. Never expand visibility or automatically load content. |

**Rejected candidates**

- Stale-session classification driving retries (`server/main_agent/workflow.rs:505–515`) could repeat side effects.
- Inferring design answers (`client/design.rs:881–903,987`) could misrepresent human intent.
- Suppressing informational notifications creates an injection-controlled visibility channel.
- Shell stdin detection has limited value because normal and streaming shell paths use null stdin (`harness-core/tools/shell.rs:203,621`).
- Semantic skill selection (`harness-agent/skills/render.rs:31–37`) adds recurring latency for modest benefit.

## 2. Refinements to existing proposals

### #4 — Telegram status question ⭐

**Hook:** `server/telegram/dispatch.rs:925–927`, inside `ChatTarget::Main`, before `run_main_prompt`. Authorization and channel-token checks already precede this point (`:522,903–918`). Avoid touching approval routing at `:1723–1735`.

1. Handle explicit commands and exact status phrases deterministically.
2. Judge only short, text-only ambiguous questions. Exclude media, explicit commands and mixed action requests.
3. Use `{intent:"status"|"mixed"|"other", scope:"current"|"named"|"all"}`.
4. Resolve job identifiers deterministically. Render a fixed Turkish template from authorized state.

`server/main_agent/mod.rs:1803–1825` already exposes busy state, queue counts and pending asks. **Do not serialize this entire object.** The inbox is shared. Enforce chat, topic and project visibility independently. Add watchdog telemetry when available.

False, mixed, unavailable or ambiguous scope → ordinary Main Agent turn. Initially run in shadow mode to measure incorrectly intercepted requests. Never allow Luna to choose a destination or generate the response.

### #5 — Task size and role selection ⭐

**Hook:** `harness-agent/tools/subagent/exec.rs:77–81`, after dry-run handling and before worker/local branching. Local role resolution occurs at `prepare.rs:300`.

`role="auto"` currently fails validation (`harness-agent/settings.rs:282`). Treat it as an explicit opt-in sentinel before role resolution.

Schema: `{size:"small"|"medium"|"large", kind:"scan"|"implementation"|"design", parallelizable:bool}`.

Map these fields to recommendations in Rust. Large, independent multi-crate work suggests a coder manager with disjoint fast workers. Never automatically spawn additional workers or override explicit roles, backend, model, permissions or account settings.

Fallback → existing selection, including omitted-role `custom` behaviour (`tools/roles.rs:1058`). Avoid recursive judging of judge calls and resumed sessions.

### Remaining proposals

| ID | Hook | Refinement and fallback |
|---|---|---|
| **0** | `harness-agent/acp/callbacks.rs:648–668` | Timer-suppressed silence only. `{ping:bool}`. Failure → ping. Hard deadline and bounded deferrals remain deterministic. |
| **1** | `harness-agent/acp/mod.rs:1759–1768` | Compare completion claims against structured tool outcomes. `{contradiction:bool}`. Failure → unchanged. One warning maximum. |
| **2** | `harness-agent/acp/callbacks.rs:648–668` | After repeated normalized calls, ask `{making_progress:bool}`. Failure → retain deterministic escalation thresholds. |
| **3** | `server/telegram/dispatch.rs:1739–1763`, `client/nvim_bridge/tab_session.rs:272–295` | `{suggest:"queue"|"steer"|"interrupt"}`. Queue immediately, offer optional user-confirmed escalation. |
| **6** | `src/docs_cli.rs:663,696–700` | `{contract_changed:bool}`. Optional advisory output outside strict exit-code calculation. Failure → silence. |
| **7** | `todo/info.md:39–41` | New opt-in review command. `{complete:bool, missing_indices:[int]}`. Failure → silence. Never move files or infer approval for ideas. |

## 3. Runtime architecture

Place `Judge`, typed tasks, verdicts and fallback reasons in **`harness-agent::judge`**. Keep `workflow-core` Sans-IO and `worker-lite` ACP-free (`architecture.md:116–122`). Prefer a closed task/verdict enum for a dynamically injectable trait.

Reuse `roles::resolve_role_with_eval` and `local_candidate_eval` (`tools/roles.rs:949,415`) for `fast`, then a dedicated `oneshot` execution profile (`oneshot.rs:52–65,399–432`). Preserve existing deterministic quota routing. Avoid spawning ordinary subagents.

**Backend enforcement**

| Backend | Required treatment |
|---|---|
| codex-acp | Read-only mode alone is insufficient. Verify native tools are unavailable. |
| agy | Require verified native-tool isolation. |
| claude-agent-acp | Override existing `ToolSearch` metadata with an empty tool set (`acp/types.rs:580–596`). |
| opencode | Require verified tool-disabled configuration. |

The current ACP prompt builder carries text without a schema (`acp/types.rs:733–740`). Native structured-output support remains unverified. For every backend, require strict whole-response JSON parsing, schema validation, bounded enums and rejection of unknown fields. Disable unverified tool-capable backends. Remove the normal plan-writing directive (`acp/mod.rs:86,1692`).

**Proposed budgets:** 1.5 seconds interactive, three seconds background, including startup and failover. One retry only within budget. Cache validated verdicts in memory for five minutes using scoped input hashes, task/schema version and model. Exclude live watchdog decisions.

Redact and bound inputs, escape `<data>` boundaries, and audit only verdict codes, latency, model, cache hit and fallback reason.

## 4. Critical design risks

- Steer is delivered with tool results (`acp/callbacks.rs:1581–1583`). A permanently blocked tool needs an independent notification path.
- Free-text `reason` and `hint` fields undermine the structured-output boundary. Use enum codes and locally rendered explanations.
- `fast` does not guarantee Luna. All five scans routed to Haiku through the configured candidate policy. Measure actual latency, cost and classification accuracy per backend before enabling automatic shortcuts.
