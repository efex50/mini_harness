# workflow-core Architecture

**Crate:** crates/workflow-core (package workflow-core 0.1.0, edition 2024, publish = false)
**Size:** 3 Rust files, about 4.0k lines including tests.
**Kind:** library crate, no binary target.

## 1. Purpose & Role in Workspace

workflow-core holds the deterministic workflow state machines of mini_harness. It is sans-IO:
a workflow receives `WorkflowEvent`s and returns `WorkflowStep` effects for an executor to run.
It never touches the network, filesystem, clock or any agent session. Time arrives as `now_ms`
inside events and contexts, and the whole state is one JSON value that the executor persists
after every call.

The crate ships two built-in workflows:

- `direct`: one handoff envelope to the Middle Manager and one strict `handoff_report` back.
- `design_loop`: a revision-bound multi-model design review. A non-voting Chair edits one living
  draft, panelists vote on its exact SHA-256, and a harness-owned ledger tracks every objection.

It is consumed by three crates, each of which supplies the executor:

- `server` (`main_agent/workflow.rs`, "Path 1") runs the registry of built-in workflows. It also
  uses `ArtifactKey`, and `sha256_hex` for binding hashes in fleet approvals and provisioning.
- `client` (`design.rs`, "Path 2") is the executor of `DesignLoop` and maps `ToolGrant` onto the
  design tools.
- `harness-agent` (`tools/design.rs`) uses the design-loop payload types for `design_review` and
  `design_edit`.

The crate has no direct dependency on harness-core, harness-agent or any async runtime.

## 2. Dependencies & Boundaries

| Dependency | Role |
|---|---|
| ring | SHA-256 for artifact digests (`sha256_bytes`, `sha256_hex`). |
| serde, serde_json | Every state, event, step and payload type; all state is persisted as JSON. |

Boundaries:

- No I/O, no threads, no timers. A timeout is an input (`WorkflowEvent::Timeout`), not a sleep.
- No ACP, fleet or REPL types. Agents are named by `AgentTarget` and `call_id`; the executor
  decides how a call is run and reports back an `AgentOutcome`.
- Operator configuration enters only through `DesignLoopInput`. Panelist specs are resolved by
  the executor from operator configuration (`spec_ref`), never from model output.

## 3. Module Map

| File | Responsibility |
|---|---|
| src/lib.rs | `Workflow` trait, boundary types (`WorkflowCtx`, `WorkflowEvent`, `WorkflowStep`, `AgentCall`, `AgentTarget`, `ToolGrant`, `OutputContract`, `ArtifactKey`, `Outcome`, `AgentOutcome`, `FailKind`, `AgentUsage`), `WorkflowRegistry` with built-ins, and `sha256_bytes` / `sha256_hex`. Declares and re-exports `design_loop` and `direct`. Unit test for registry names and the SHA-256 vector. |
| src/direct.rs | `Direct` workflow: envelope rendering, strict `HandoffReport` parsing (32 KiB cap), and the single optional human question. |
| src/design_loop.rs | `DesignLoop` workflow: configuration (`LoopCfg`, `Budget`, `ChairSpec`, `QuorumMode`, `RoundMode`, `OnUnavailable`), the persisted `DesignLoopState` with `Phase`, ledger and round bookkeeping, fenced-payload parsing (`parse_fenced_review`, `parse_fenced_edit`), consensus (`quorum`, `converged`), prompt and final-artifact rendering, and the human-decision handler. Holds most of the crate's tests. |

## 4. Core Types & Data Flow

### 4.1 Boundary types

| Type | Role |
|---|---|
| `Workflow` | Trait: `name`, `start(ctx) -> (state, steps)`, `on_event(&mut state, event) -> steps`. |
| `WorkflowStep` | Effects: `PromptManager`, `PromptMain`, `AskHuman`, `RunAgents`, `WriteArtifact`, `Emit`, `Wait`, `Done(Outcome)`. |
| `WorkflowEvent` | Inputs: `ManagerReport`, `HumanReply`, `MainNote`, `Timeout`, `AgentResult`, `ArtifactWritten`, `Cancel`. |
| `AgentTarget` | `Main`, `Manager`, `ChairIsolated { initiator }`, `Panelist { id, spec_ref }`. |
| `ToolGrant` | `None`, `ReadOnly`, `DesignReview`, `DesignEdit`. |
| `OutputContract` | `ToolCall(name)` (validated tool input, fenced block as fallback), `Fenced(tag)`, `Text`. |
| `ArtifactKey` | `Brief`, `Draft(n)`, `Ledger`, `Review { round, panelist }`, `Final`. |
| `Outcome` | `Completed`, `Adopted`, `SavedOnly`, `Cancelled`, `Failed`. |
| `AgentOutcome` / `FailKind` | `Ok { payload, text_tail, usage, effective_target }` or `Failed { kind, detail }`; kinds are `Quota`, `Timeout`, `InvalidOutput`, `BackendCrash`, `Unavailable`. |

Driver contract:

- `RunAgents` carries calls that may run concurrently. The executor must deliver exactly one
  `AgentResult` per `call_id`.
- `ChairIsolated` means a snapshot or fork seeded from the initiator. The executor must never
  resume or mutate the initiator's live session.
- `WriteArtifact` carries the bytes and their SHA-256; the executor confirms with
  `ArtifactWritten { key, ok }`.
- `Done` is terminal. Later events for a finished workflow return `Wait`.

### 4.2 WorkflowRegistry

`with_builtins()` registers `direct` and `design_loop`. `register` replaces an entry with the same
name, `get` returns a shared handle, and `names` lists the registered names in sorted order.

### 4.3 `direct`

- Input is either a plain string (the spec) or a `DirectInput` object (`title`, `spec`,
  `acceptance`; unknown fields rejected).
- `start` emits one `PromptManager` containing a `# Handoff <id>` envelope. It asks the manager
  to end with a fenced `handoff_report` JSON block: `status` (`done`, `partial`, `blocked`,
  `failed`), `summary`, `changed_files`, `tests`, `open_questions`.
- `ManagerReport` is parsed strictly (`deny_unknown_fields`, 32 KiB cap). An invalid report
  finishes as `Failed`. `blocked` and `failed` finish as `Failed`; `done` and `partial` finish as
  `Completed`.
- Non-empty `open_questions` raise one `AskHuman` (options `continue` and `cancel`, TTL 24 h).
  Choice 1 cancels. Any other reply that has text or a choice re-prompts the manager with the
  reply text, or with a best-judgement default when only a choice is given.
- `Cancel` finishes the workflow as `Cancelled`.

### 4.4 `design_loop`

Input and configuration:

- `DesignLoopInput` carries the brief, panelists (ids are artifact file names: at most 48 safe
  characters, unique), `LoopCfg` and `Budget`.
- `LoopCfg` defaults: 5 rounds (clamped to 2..=8, `HARD_MAX_ROUNDS`), `TwoThirds` quorum,
  at least 2 voters, `Parallel` rounds, `Pause` on an unavailable panelist, and the Chair given
  by `ChairSpec` (`Initiator` by default; `Main`, `Manager`, `Panelist(id)` or `Model(backend/model)`).
- `Budget` defaults: 600 s per call, 40 calls, optional token and cost limits. It warns at 80%
  and hard-stops at 100%.
- Size caps: review 16 KiB, draft 128 KiB, edit envelope 4x the draft, text fields 2 KiB.

Flow:

1. `start` emits the `Brief` artifact and calls the Chair with `Resume::Draft`.
2. The Chair's draft becomes the current revision (`current_rev`, `current_sha`). Each review
   round sends the same draft to the active panelists as `RunAgents`, in parallel or sequentially
   according to `RoundMode`.
3. Panelist payloads are validated (fenced JSON, last block wins, prompt-injection-shaped output
   rejected). Each issue is raised, updated or closed through the ledger. Only the raiser or the
   human may close an issue, and a second reopen escalates to a human.
4. `converged` requires the quorum of approvals on the current SHA (`quorum`: `TwoThirds` is
   `max(2, ceil(2n/3))`, `Unanimous` is `n`), no open blocking issues, and a substantive draft.
   Abstentions never count as approval. A stale approval for an earlier SHA is rejected.
5. Otherwise the Chair integrates the open issues into a new revision (`Integrating`). The
   Chair's edit must match its base SHA; a mismatch retries once, then asks the human.
6. Stalemate, the round limit or budget exhaustion moves the loop to `AwaitHuman` with a
   `PendingAsk`. `HumanAction` covers `Decide`, `Continue`, `FinalizeDraft`, `Retry`, `Drop`,
   `Adopt`, `SaveOnly`, `Reopen` and `Abort`. Replies for another ask id are ignored; `resume`
   records where the loop continues.
7. On convergence or adoption, the final artifact is written: the approved revision verbatim
   plus a deterministic appendix (`appendix`), with its SHA-256 recorded in `final_sha`.

Phases: `Drafting`, `Reviewing { round }`, `Integrating { round }`, `Freeze`,
`AwaitHuman { ask_id, reason, resume }`, `Adopting`, `Done`.

Prompts wrap untrusted text in data frames (`data`) that content cannot close. Issue text is
rendered per viewer (`issues_text`), and panelists are referred to by alias (`alias`).

### 4.5 Persistence

`DesignLoopState` derives serde for every field. `serde_restart_mid_round_preserves_pending_and_ledger`
covers resuming a mid-round state, and `corrupt_state_fails_closed` covers unparseable state,
which finishes as `Failed` rather than guessing.

## 5. Invariants

- Same events in, same steps out: no clock, randomness or I/O inside a workflow.
- Every `RunAgents` call id gets one result; results for unknown or stale calls are ignored or
  rejected, never applied.
- An approval is valid only for the exact draft SHA it was given for.
- Abstentions and stale votes never count toward convergence.
- Panelist ids, sizes and output counts are bounded; oversized or malformed payloads are rejected.
- Terminal state is absorbing: after `Done`, every event returns `Wait`.
- Corrupt persisted state fails closed with `Outcome::Failed`.

## 6. Testing

29 `#[test]` functions:

| Module | Count | Coverage |
|---|---|---|
| src/lib.rs | 1 | registry names and the SHA-256 vector |
| src/design_loop.rs | 28 | quorum table; convergence, abstention and staleness; round and budget limits; human decisions and resume; fallback substitution; fenced-payload selection; prompt-injection and data-frame escaping; final artifact bytes; serde restart and corrupt state |
| src/direct.rs | 0 | no unit tests of its own; the module is exercised only through the executor |

Run with `cargo test -p workflow-core`.
