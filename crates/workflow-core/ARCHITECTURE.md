<!-- synced_at: 62a333d -->
# workflow-core — Architecture

**Package:** `workflow-core` 0.1.0, edition 2024, `publish = false`. Library crate, no binary.
Deterministic sans-IO workflow state machines. See `API.md` for the exact public contract.

## 1. Purpose & Role

workflow-core holds the deterministic workflow state machines of mini_harness. It is sans-IO: a
workflow receives `WorkflowEvent`s and returns `WorkflowStep` effects for an executor to run. It
never touches the network, filesystem, clock or any agent session. Time arrives as `now_ms` inside
events and contexts, and the whole state is one JSON value the executor persists after every call.

Built-in workflows:

- `direct`: one handoff envelope to the Middle Manager and one strict `handoff_report` back.
- `design_loop`: a revision-bound multi-model design review. A non-voting Chair edits one living
  draft, panelists vote on its exact SHA-256, and a harness-owned ledger tracks every objection.

Consumers (each supplies the executor):
- `server` (`main_agent/workflow.rs`, "Path 1"): registry of built-in workflows; also uses
  `ArtifactKey` and `sha256_hex` for binding hashes in fleet approvals and provisioning.
- `client` (`design.rs`, "Path 2"): executor of `DesignLoop`, mapping `ToolGrant` onto design tools.
- `harness-agent` (`tools/design.rs`): design-loop payload types for `design_review`/`design_edit`.

No dependency on harness-core, harness-agent or any async runtime.

## 2. Dependencies & Boundaries

| Dependency | Role |
|---|---|
| `ring` | SHA-256 for artifact digests (`sha256_bytes`, `sha256_hex`). |
| `serde`, `serde_json` | Every state, event, step and payload type; all state persisted as JSON. |

- No I/O, threads or timers. A timeout is an input (`WorkflowEvent::Timeout`), not a sleep.
- No ACP, fleet or REPL types. Agents are named by `AgentTarget` and `call_id`; the executor
  decides how a call is run and reports back an `AgentOutcome`.
- Operator configuration enters only through `DesignLoopInput` (with optional `DesignPromptConfig`) and `DirectInput` (with optional `OrchestrationPromptParams`). Panelist specs are resolved by the executor from operator configuration (`spec_ref`), never from model output.

## 3. Layers / Module Map

| Path | Responsibility |
|---|---|
| `src/lib.rs` | `Workflow` trait, boundary types, `WorkflowRegistry`, `sha256_bytes`/`sha256_hex`. Declares and re-exports `design_loop` and `direct`. |
| `src/direct.rs` | `Direct` workflow: envelope rendering with caller-injected `OrchestrationPromptParams` (`orchestration_instructions`) and cached `report_instructions()` (generated from `CANONICAL_REPORT_KEYS`/`ReportStatus::ALL`), strict `HandoffReport` extraction/parsing (32 KiB cap), single optional human question. |
| `src/design_loop.rs` | `DesignLoop` workflow entry: configuration, `DesignPromptConfig` re-export, persisted state, consensus, prompts, human-decision handler. |
| `src/design_loop/` | Sub-architecture in `src/design_loop/ARCH.md` (`state` including `DesignPromptConfig`, `types`, `parse`, `convergence`). |

## 4. Decisions & Rationale

- **Sans-IO seam.** Keeping time and side effects outside makes workflows replayable and unit
  testable without an executor. `now_ms` rides in events/contexts.
- **JSON state as the only persistence.** The executor serializes after every call; corrupt state
  is detected on the next event and fails closed (`Outcome::Failed`) rather than guessing.
- **Revision-bound voting.** An approval is valid only for the exact draft SHA it was given for,
  which prevents a stale "approve" from counting after the draft changes.
- **Boundaries over trust.** All model output is parsed strictly (`deny_unknown_fields`, byte
  caps, fenced last-block-wins) and untrusted text is wrapped in unclosable data frames.

## 5. Core Data Flow

- `Workflow::start(ctx)` builds initial state and returns the first effects.
- `Workflow::on_event(state, event)` mutates state and returns effects.
- Driving contract:
  - `RunAgents` carries calls that may run concurrently; the executor must deliver exactly one
    `AgentResult` per `call_id`.
  - `ChairIsolated` means a snapshot/fork seeded from the initiator; the executor must never
    resume or mutate the initiator's live session.
  - `WriteArtifact` carries bytes and their SHA-256; the executor confirms with
    `ArtifactWritten { key, ok }`.
  - `Done` is terminal; later events for a finished workflow return `Wait`.

`design_loop` flow (details in `src/design_loop/ARCH.md`): `start` emits the `Brief` artifact and
calls the Chair (`Resume::Draft`); the Chair's draft becomes the current revision; each review
round sends the same draft to active panelists; payloads update the ledger; `converged` requires a
quorum of approvals on the current SHA with no open blocking issues and a substantive draft;
otherwise the Chair integrates issues into a new revision; stalemate/round-cap/budget moves to
`AwaitHuman`; on convergence or adoption the final artifact (approved revision + deterministic
appendix) is written and its SHA-256 recorded.

## 6. Invariants

- Same events in, same steps out: no clock, randomness or I/O inside a workflow.
- Every `RunAgents` call id gets one result; results for unknown or stale calls are ignored or
  rejected, never applied.
- An approval is valid only for the exact draft SHA it was given for.
- Abstentions and stale votes never count toward convergence.
- Panelist ids, sizes and output counts are bounded; oversized or malformed payloads are rejected.
- Terminal state is absorbing: after `Done`, every event returns `Wait`.
- Corrupt persisted state fails closed with `Outcome::Failed`.

## 7. Gotchas

- `WorkflowRegistry::names()` and `get()` key on `workflow.name()`; `register` silently replaces an
  entry with the same name.
- `direct` accepts either a plain string or a `DirectInput` object (whose `orchestration: OrchestrationPromptParams` defaults when omitted); unknown fields are rejected.
- `DesignLoopInput.prompt_config` is optional; omitted `prompt_config` in input or legacy persisted `DesignLoopState` loads with `DesignPromptConfig::default()` (`design_review`, `design_edit`, `60%`).
- `design_loop` clamps `max_rounds` to `2..=HARD_MAX_ROUNDS` and `min_voters` to at least 2 in
  `DesignLoopState::new`; a panelist id must be non-empty, ≤48 chars, ASCII alnum/`-`/`_`, and
  unique (ids become artifact file names).
- A panelist acting as Chair is removed from the voting set.
- Tests: `cargo test -p workflow-core` (registry/SHA-256 vector in `lib.rs`; most coverage in
  `design_loop/tests.rs`). `direct` has no unit tests of its own; it is exercised through the
  executor.
