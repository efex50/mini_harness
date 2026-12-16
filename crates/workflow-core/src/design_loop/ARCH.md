<!-- synced_at: HEAD_AFTER_COMMIT -->
# design_loop — internal architecture

Sub-architecture of `crates/workflow-core/src/design_loop/`. Entry and public contract are in
`../../API.md`; `state.rs` is the bulk of the machine. This file describes internal flow only.

## Module split

| File | Contents |
|---|---|
| `../design_loop.rs` | `DesignLoop` + `Workflow` impl. `start` builds `DesignLoopState::new`, emits `Brief`, calls the Chair (`Resume::Draft`). `on_event` deserializes state, runs `handle`, re-serializes; corrupt state → `Done(Failed)`. |
| `types.rs` | Configuration (`LoopCfg`, `Budget`, `ChairSpec`, `QuorumMode`, `RoundMode`, `OnUnavailable`, `PanelistSpec`, `DesignLoopInput`), turn payloads, and all persisted state types. `pub use types::*` re-exports them. |
| `state.rs` | `DesignPromptConfig`, `DesignLoopState::new` (input validation, chair selection), and the event handler (`handle`): round assembly, ledger updates, integration, human asks, finalization. Most tests live in `tests.rs`. |
| `parse.rs` | Fence detection (`fence`, `last_fenced`), JSON parsing with byte caps, `parse_fenced_review`/`parse_fenced_edit` and `*_with_label` variants, and `review_from`/`edit_from` (tool payload or fenced fallback reading `DesignPromptConfig::effective_{review,edit}_tool` via `parse_fenced_{review,edit}_with_label`). |
| `convergence.rs` | `quorum`, `converged`, `substantive` (section-coverage ≥ `DesignPromptConfig::min_coverage_pct`, default 60%), `top_sections`. |

Only `converged`, `quorum`, `parse_fenced_edit`, `parse_fenced_review`, `DesignPromptConfig` and all `types::*` are public; everything else is `pub(super)`/private.

## Flow

1. `new` clamps `max_rounds` to `2..=HARD_MAX_ROUNDS` and `min_voters` to ≥2, validates panelist
   ids (non-empty, ≤48 chars, ASCII alnum/`-`/`_`, unique) and picks the Chair from `ChairSpec`
   (`Initiator` wrapped as `ChairIsolated`, or a `Panelist`/`Model`). A Chair taken from the panel
   loses its vote; the remaining voters must be ≥ `min_voters`.
2. `Drafting`: Chair produces the first draft (`Resume::Draft`). Its bytes become `current_rev` /
   `current_sha`.
3. `Reviewing { round }`: send the same draft to active (non-dropped) panelists as `RunAgents`,
   parallel or sequential per `RoundMode`. Each `AgentResult` is parsed (fenced last-block-wins,
   prompt-injection-shaped output rejected) and applied: issues are raised/updated/closed in the
   ledger; only the raiser or the human may close an issue; a second reopen escalates to human.
4. `converged` (see `API.md`): quorum of `Approve` on `current_sha`, no open blocking issues, no
   `NeedsHuman`, `current_rev >= 2`, every active panelist substantive. On success → `Freeze` →
   final artifact (`Adopting`).
5. Otherwise `Integrating { round }`: Chair integrates open issues into a new revision. The edit's
   `base_sha` must equal the current SHA; a mismatch retries once, then asks the human.
6. Stalemate, round cap or budget exhaustion → `AwaitHuman { ask_id, reason, resume }` with a
   `PendingAsk`. Replies for another `ask_id` are ignored.

## Human actions

`HumanAction` (`Decide`, `Continue`, `FinalizeDraft`, `Retry`, `Drop`, `Adopt`, `SaveOnly`,
`Reopen`, `Abort`) is paired with `PendingAsk.options` by index; `resume` records where the loop
continues after the ask resolves.

## Budget

`Budget` tracks calls/tokens/cost. `allows` blocks new calls at 100%; `near_limit` is `≥80%`
(triggering a warning via `warned`); `extend` implements a human-approved "+50%" increase and resets
`warned`.

## Sizes & limits

Review payload 16 KiB, draft 128 KiB, edit envelope 4× draft, free-text fields 2 KiB, title 120
chars. Caps are enforced in `parse.rs` and `state.rs` before content enters state.

## Gotchas

- State is persisted as JSON between calls; `serde_restart_mid_round_preserves_pending_and_ledger`
  and `corrupt_state_fails_closed` cover restart and malformed state. `DesignPromptConfig` is
  optional on `DesignLoopInput` and persisted in `DesignLoopState` with `#[serde(default)]`
  (defaulting to `design_review`, `design_edit`, `60`). Blank tool names fall back to defaults for
  prompt rendering, `OutputContract::ToolCall`, and fenced-block fallback parsing; `substantive`
  reads `prompt_config.min_coverage_pct` (standalone `parse_fenced_review`/`parse_fenced_edit`
  still use the default fence labels).
- Approvals and abstentions are revision-bound: a vote only counts for the SHA it named, and
  `Abstain` never counts as approval.
- Prompts wrap untrusted text in unclosable data frames; issues are rendered per viewer and
  panelists are addressed by alias, never by real id in peer-facing prompts.
