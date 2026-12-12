# Design Loop Plan: Revision-Bound Multi-Model Architecture Review

> **Status: Historical Plan** — This design plan has been implemented. See [`architecture.md`](../architecture.md), [`crates/workflow-core/architecture.md`](../crates/workflow-core/architecture.md), and [`crates/harness-agent/architecture.md`](../crates/harness-agent/architecture.md) for the current implementation.

> **Status:** 📋 **Planned** (2026-12-07). Seam: [`orchestrator_architecture_plan.md` §6](orchestrator_architecture_plan.md#6-pluggable-loop-seam-sans-io-workflow). Tracked in [`TODO.md`](../TODO.md) Faz 6b.
> **Reviewed with:** `claude/opus` (Claude CLI `--model opus --permission-mode plan`, verified against `crates/harness-agent/src/backends/`, `crates/harness-agent/src/config.rs`, `src/main.rs` `advise`, and `crates/repl-core/src/api.rs`).

---

## 1. Core Model (Artifact-Centric, Not Raw Chat)

A configurable panel of heterogeneous models (e.g., `gpt-astra`, `gemini-carbon`, `claude-opus`, `gemini-neon`) reviews a **single living draft (`draft_vN.md`)** maintained by a **non-voting Chair**, backed by a deterministic, harness-owned **issue ledger (`ledger.json`)**.

Why this replaces raw append-only multi-agent chat + concatenated final summaries:
- **Bounded context & cost:** Each panelist turn is a fresh session receiving `O(|brief| + |draft| + |diff| + |ledger slice|)`, avoiding `O(N·R²)` transcript blow-up across rounds.
- **No lost objections or drift:** Every objection is a tracked issue (`I-n`) with deterministic harness-assigned IDs and state transitions — never buried in prose.
- **No sycophancy / false consensus:** Round 1 is blind and parallel (`approve` disallowed); peer issues are anonymized (`R1..Rn`); `approve` requires a substantive pass covering `≥ 60%` of draft sections.
- **Revision-bound votes:** Votes bind to the exact `draft_sha` (SHA-256). Any edit producing `v(N+1)` automatically invalidates all prior approvals.
- **Exact approved output:** `final/ARCHITECTURAL_PLAN.md` is the **exact approved Release Candidate draft verbatim** plus a **deterministically generated Design Record appendix** — never an un-voted LLM summary concatenation.

### Initiator / Chair Role (`MainAgent` vs `Middle Manager`) & Session Isolation
- **`MainAgent`** primarily acts as the **user-facing assistant** across Telegram / Web / REPL / Neovim (routing requests, surfacing `AskHuman` decision cards, reporting progress, holding user-level preferences/memory).
- **`chair = "initiator"` (default in Path 1, always non-voting — `chair_votes = false`):**
  - When a project's **Middle Manager** initiates a design loop for its project, **that Middle Manager acts as the non-voting Chair/Editor**, bringing its project memory (`<subdir>/.mini_harness/manager/MEMORY.md`) and project context directly into the loop.
  - **Chair session isolation (no context pollution):** The Design Loop opens an **isolated Chair session** seeded with a read-only snapshot of `.mini_harness/manager/MEMORY.md` + project primer (or `session/fork` when supported), leaving the live `project.manager_session_id` and `MEMORY.md` **completely untouched** during rounds 1..R. If aborted/saved-only, zero pollution enters the Middle Manager's main thread. On human `adopt`, the hub writes `docs/ARCHITECTURAL_PLAN.md` (with the Design Record appendix) and sends **one clean `direct` handoff** to `project.manager_session_id` so the Middle Manager resumes clean and reads only the approved plan.
  - When **MainAgent** initiates a cross-project or greenfield design loop, **MainAgent** acts as the non-voting Chair/Editor in an isolated design turn (bringing `<data>/main_agent/MEMORY.md`).
  - Explicit override `chair = { panelist = "opus" }` is also supported (that panelist acts as editor and **loses its vote**).
  - In **Path 2** (local CLI / REPL / Neovim), the Chair is a configured `backend/model`.

### Editor Bias Mitigation
- **Required disposition:** The Chair must answer every open/reopened issue with `accepted` (referencing the revision that addressed it), `rejected` (with rationale), or `needs_human`. The harness rejects any Chair turn that omits an open issue.
- **Raiser-only close:** `accepted` moves an issue to `addressed` (not `closed`). Only the original reviewer (via `verify`) or a human closes a blocking issue. A reviewer may reopen an issue at most once; a second reopen automatically escalates to `AskHuman`.
- Reviewers may optionally attach `proposed_text` (anchor + replacement ≤ 4 KiB) to an issue; the Chair decides whether to adopt it, avoiding N-way merge conflicts.

---

## 2. Artifacts & Issue Lifecycle

```text
Path 1: <data>/main_agent/designs/<design_id>/   (0700 dir, 0600 files, symlink-refusing)
Path 2: <cwd>/.mini_harness/designs/<design_id>/
  brief.md                         # human request + scope (immutable after start)
  state.json                       # DesignLoopState (serde) — single source of truth
  drafts/v{n}.md                   # immutable per revision; SHA-256 recorded in state
  ledger.json                      # rendered view of state.ledger (issues + decisions)
  reviews/r{k}-{panelist}.json     # raw validated review payloads (audit)
  final/ARCHITECTURAL_PLAN.md      # approved RC draft verbatim + generated Design Record
```

```text
Issue lifecycle (deterministic, harness-owned):
 open ──chair:accepted(revN)──► addressed ──raiser:verify──► closed
   │                                  └──raiser:reopen (≤1)──► open (2nd reopen → needs_human)
   ├──chair:rejected(rationale)──► disputed ──raiser:withdraw──► closed
   │                                   └──raiser:insist──► needs_human
   └──chair/anyone:needs_human───────────────────────────► needs_human
 needs_human ──HumanReply──► decided{by:human}   (binding; cannot be reopened by panelists)
```

---

## 3. Turn Contracts & Consensus Semantics

### 3.1 Validated Tool Calls (Never Raw `<ok>` / `<skip>` Text)
Raw `<ok>` or `<skip>` text in prose is **never accepted** (vulnerable to accidental quoting in code/text or prompt injection from untrusted repo files). Instead:
- **Primary (MCP-capable backends: `agy`, `claude`, `claude-adapter`, `opencode`):** Harness exposes `design_review` **only** inside panelist sessions via `Toolset::DesignReview` (`Toolset::ReadOnly` + `design_review`), and `design_edit` inside Chair sessions. Exactly one successful call per `call_id` is accepted.
- **Fallback (tool-less / custom backends):** The **last** fenced block of the final assistant message must be `` ```design_review `` (or `` ```design_edit ``) with strict serde JSON (`deny_unknown_fields`, ≤ 16 KiB for reviews, ≤ 128 KiB draft for edits). Any block elsewhere is ignored. Invalid output triggers 1 retry with the validation error, then `abstain{reason:"invalid_output"}`.

```jsonc
// design_review input schema (both MCP tool and fallback fenced block)
{
  "call_id": "dl_7:r3:astra",          // echoed from prompt; must match
  "draft_sha": "9f3c...",              // must equal current_sha for approve
  "verdict": "approve|request_changes|comment|abstain|escalate",
  "checked": [                         // REQUIRED for approve (substantive pass >= 60% top-level sections)
    {"section": "§4 Persistence", "evidence": ["crates/server/src/fleet/server.rs:5228"]}
  ],
  "issues": [{
    "severity": "blocking|non_blocking",
    "section": "§3.2",
    "title": "<=120 chars",
    "body": "<=2 KiB",
    "evidence": ["path:line"],
    "proposed_text": "optional replacement <=4 KiB",
    "alternatives": [{"label": "A", "tradeoff": "..."}]
  }],
  "issue_updates": [{"id": "I-12", "action": "verify|reopen|withdraw|insist", "note": "..."}],
  "escalation": {"question": "...", "options": ["...", "..."]},
  "notes_to_self": "<=2 KiB private scratchpad carried to next turn"
}
```

```jsonc
// design_edit input schema (Chair)
{
  "base_sha": "...",                   // must equal current_sha
  "draft_markdown": "...(<=128 KiB)",
  "dispositions": [{"id": "I-3", "action": "accepted|rejected|needs_human", "rationale": "..."}],
  "changelog": "<=2 KiB"
}
```

### 3.2 Verdicts & Pure Consensus Predicate

| Verdict | Meaning | Effect on Consensus |
|---|---|---|
| `approve { draft_sha }` | Approve this exact revision | Counts **only** if `draft_sha == state.current_sha`; older SHAs are marked `stale` and ignored. |
| `request_changes { issues[] }` | ≥ 1 `blocking` issue | Blocks consensus until closed by raiser or human. |
| `comment { issues[] }` | Only `non_blocking` issues | Does not block; included under "Notes" in the final appendix. |
| `abstain { reason }` | Out of domain / nothing to add | **Never counts toward quorum** (so 4× `abstain` cannot approve a broken/empty draft). |
| `escalate { question, options[≥2] }` | Product/business decision needed | Creates a `needs_human` issue → `WorkflowStep::AskHuman`. |

```text
converged(state) :=
     phase == Review
  ∧  open_blocking == 0  ∧  needs_human == 0
  ∧  ∀ voter v ∈ active_voters:
        last_vote(v).rev_sha == current_sha
        ∧ last_vote(v).verdict ∈ {approve, abstain}
        ∧ substantive_pass(v)
  ∧  |{v : approve on current_sha}| ≥ quorum    // default ceil(2/3 * |active_voters|), min 2 (or unanimous if configured)
  ∧  current_rev ≥ 2                             // at least one integration cycle happened
```

---

## 4. Anti-Sycophancy, Resilience & Budgets

- **Blind parallel Round 1:** All panelists review `brief + draft v1` concurrently without seeing peer reviews; `approve` is rejected in Round 1.
- **Anonymized ledger:** In Rounds 2+, peer issues are labelled `R1..Rn` (real model names remain in `state.json` and are visible to the Chair and human).
- **Parallel rounds by default** (`mode = "parallel"`, optional `"sequential"`): all reviewers evaluate the same revision concurrently, reducing anchoring and wall-clock latency (`max(call)` vs `sum(call)`).
- **Stalemate & round caps:** `max_rounds` (default `5`, hard cap `8`) or 2 consecutive rounds with unchanged SHA + blocking issue set → `AskHuman` with **ledger-generated decision cards** (issue title, alias, Chair rationale, `alternatives[]`, buttons + free text). Human replies become binding `Decision{by:human}`.
- **Budgets:** `per_call_timeout_secs` (default `600s`), `max_calls`, plus optional `max_tokens` / `max_cost_usd` accounted from `harness-agent/src/usage.rs`. Warning emitted at 80%; hard stop at 100% → `AskHuman` (`[continue +X] [finalize best-effort as DRAFT] [abort]`).
- **Backend quota / crash resilience:** Each panelist has an ordered `fallback` chain (reusing `advise --fallback` parsing). Any fallback substitution records `effective_target` and **invalidates that panelist's prior approvals**. If the chain is exhausted, `on_unavailable = pause` (default) pauses with `AskHuman` (`[retry later] [drop panelist] [abort]`) or `drop` drops down to `min_voters` (default `2`). State persists after every event so restarts resume cleanly.

---

## 5. Grounding, Scope & Operator-Only Panel Config

- **Read-only grounding:** Panelists run with `Toolset::DesignReview` (`ls`, `read`, `search`, `design_review`) in `PermissionMode::Plan` (`allow_agent_tools=false`, `allow_outside_workspace=false`, `persist_history=false` — matching `advise --read-only`).
  - **Path 1 project designs:** Run as `fleet/run_task` on `project.worker_id` with `subdir = project.subdir`, **L0 only**, no `scope_request`, no `resume_session`. Requires `WorkerCapabilities.backends: Vec<String>` (installed backend commands on worker); if missing, falls back along the panelist chain or runs ungrounded on the server slot (`grounded: false` recorded in appendix).
  - **Greenfield designs:** Server local ACP slot in neutral dir, no file tools.
  - **Path 2 local designs:** Local `AcpSession` with `WorkspaceGuard::new(cwd, false)` (L0).
  - **Evidence check (optional):** Hub checks `evidence` `path:line` entries via worker read RPC and marks mismatches with `⚠ unverified evidence`.
  - **Prompt-injection framing:** All repo content, peer issues, and project memory are wrapped in `<data ...>` blocks; reviewer output is **never** written directly into `MEMORY.md` (only a redacted pointer is recorded after human adoption).
- **No hardcoded model names & named custom backends:**
  - Add operator-authored `[custom_backends.<name>]` (`cmd`, `args`) in `settings.json` (Path 2) / `serve.toml` (Path 1), referenced as `custom:<name>/<model>` (e.g., `custom:astra/gpt-astra`).
  - Panel definitions (`[design.panels.<name>]`) live **exclusively** in operator config (admin API with step-up / local settings). `MainAgent`, `Middle Manager`, and Telegram can only reference configured panel names — never supply raw `cmd` or arbitrary targets.

```toml
[custom_backends.astra]
cmd  = "/opt/astra/bin/astra-acp"
args = ["--acp"]

[design.panels.default]
chair          = "initiator"          # "initiator" (Middle Manager or MainAgent) | "main" | { panelist = "opus" } | "claude/opus" (Path 2)
mode           = "parallel"           # | "sequential"
max_rounds     = 5
quorum         = "2/3"                # | "unanimous"
min_voters     = 2
on_unavailable = "pause"              # | "drop"
budget         = { per_call_timeout_secs = 600, max_calls = 40, max_cost_usd = 15.0 }
grounding      = "project"            # | "none"

[[design.panels.default.panelist]]
id = "astra";  target = "custom:astra/gpt-astra"; fallback = ["opencode/openai/gpt-5"]; reasoning = "high"
[[design.panels.default.panelist]]
id = "carbon"; target = "agy/gemini-carbon";      fallback = ["gemini/gemini-3-pro"]
[[design.panels.default.panelist]]
id = "opus";   target = "claude/opus";            fallback = ["agy/claude-opus-5-5"]
[[design.panels.default.panelist]]
id = "neon";   target = "agy/gemini-neon"
```

---

## 6. Finalization, Handoff & Path 2 Reuse

1. **Freeze → Release Candidate → Final Vote:** Once `open_blocking == 0` and all `addressed` issues are verified, Chair produces an editorial-only Release Candidate (`rev = RC`), panelists vote on `RC`'s SHA, and upon `converged(state)` the harness writes `final/ARCHITECTURAL_PLAN.md`:
   - Approved RC draft **verbatim** (byte-identical to approved SHA), plus
   - Deterministically rendered `## Appendix — Design Record` (approvals/abstentions, decisions `D-n`, rejected alternatives, non-blocking notes/dissent, deferred open questions, provenance & cost).
2. **Path 1 Adoption → Middle Manager Handoff:**
   - Human sees `AskHuman` adoption card (`[adopt → project X] [save only] [reopen]`).
   - On `adopt`, the hub writes `docs/ARCHITECTURAL_PLAN.md` (or `docs/designs/<id>.md` if existing) inside `project.subdir` via the worker file-write RPC (L0, hash-pinned) and starts `handoff{project_id, workflow:"direct", spec: "Implement docs/ARCHITECTURAL_PLAN.md (sha ...)", acceptance: [...]}` for the **Middle Manager**.
   - `MainAgent` receives a short `PromptMain` summary and may save a redacted pointer in memory.
3. **Path 2 Local Reuse (`crates/workflow-core` + `crates/client/src/design.rs`):**
   - Extract `advise`'s attempt + fallback loop into `harness_agent::oneshot::run(...)`.
   - Expose `mini_harness design "<brief>" --panel default [--panelist ...] --chair ... --read-only --out docs/ARCHITECTURAL_PLAN.md`, REPL `/design`, and Neovim `:MhDesign` (`design` tab with draft pane, ledger panel, and decision float).

---

## 7. Code Layout & Verification

- **`crates/workflow-core`** *(new pure crate — `serde` + `sha2` only, zero I/O / `tokio`)*: `Workflow`, `WorkflowStep`, `WorkflowEvent`, `WorkflowRegistry`, `design_loop::{DesignLoop, DesignLoopState, Ledger, consensus}`.
- **`crates/server/src/main_agent/workflow.rs`**: Path 1 executor (`RunAgents` via fleet/local slot, `WriteArtifact` via `MainAgentStore`).
- **`crates/client/src/design.rs`**: Path 2 executor (`JoinSet` concurrency, TTY/Neovim `AskHuman`).
- **`crates/harness-agent/src/oneshot.rs`**: shared oneshot + fallback runner extracted from `advise`.
- **`crates/harness-agent/src/settings.rs` & `backends/`**: named `custom_backends.<name>` support.

**Tests:**
- `cargo test -p workflow-core`: scripted-event tables covering stale approval after edit, 4× `abstain` never converging, Round-1 `approve` rejected, `reopen > 1 → AskHuman`, stalemate/`max_rounds`/budget → `AskHuman`, fallback invalidating vote, and serde mid-round restart round-trip.
- Prompt-injection tests: repo files containing `<ok>` or fake `` ```design_review `` blocks inside tool output have zero effect; non-final fenced blocks ignored; `call_id`/`draft_sha` mismatch rejected.
- `tests/e2e_design_loop.rs` (mock ACP backends): 3 panelists converge on rev 3; `final/ARCHITECTURAL_PLAN.md` == approved draft verbatim + generated appendix; `adopt` writes hash-pinned file into project subdir and launches a `direct` handoff to the Middle Manager.

## Open Decisions to Confirm Before Faz 6b Implementation

1. **Default quorum:** `⌈2/3⌉` with zero open blocking issues (Opus's recommendation, so one unavailable/weak model can't deadlock the loop) vs strict unanimity (`100%`).
2. **Panelist visibility for Chair:** Opus recommends showing real model identities to the Chair & human, while keeping peer issues anonymized (`R1..Rn`) for panelists.
3. *(Resolved — Telegram UX)* **No new Telegram slash commands** (no `/design`, `/provision`, `/handoff`): the user talks naturally to `MainAgent` on Telegram, `MainAgent` invokes the `design_loop` / `handoff` / `provision` tools, and Telegram only surfaces inline **Accept/Approve / Deny / Cancel** buttons (plus existing minimal `/status`, `/approvals`, `/cancel`).
