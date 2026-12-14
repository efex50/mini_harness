<!-- synced_at: 970cefe -->
# repl-core — Architecture

Code-grounded overview of `crates/repl-core` (Scope: `Cargo.toml`, `src/*.rs`). Cross-crate
behavior is a boundary, not claimed as code here. The exact public contract is in `API.md`.

## 1. Purpose & Role

repl-core is the frontend-independent logic of the interactive REPL: turn state, prompt queueing,
transcript construction, slash-command parsing/completion, and approval bookkeeping. It also
provides three explicit I/O helpers: session locks, path confinement, and event recording.

**Current adoption:** the Neovim bridge (`client::nvim_bridge`) holds one `ReplCore` per tab. The
terminal REPL (`client::repl`) does not use this crate yet, though it was designed to be shared.

**Sans-IO boundary.** `ReplCore::handle` takes a `CoreInput` and returns `Effect`s for a driver to
carry out. The core spawns nothing, awaits nothing, and touches no terminal, file or network. No
`crossterm`, `tokio` or `harness-agent` dependency. File I/O is confined to `lock`, `confiner` and
`record`, which the state machine never calls. Crate root denies `clippy::print_stdout` /
`clippy::print_stderr`.

## 2. Dependencies & Boundaries

| Dependency | Use |
|---|---|
| `harness-core` | `PermissionMode`, `cast` writer/types, `redact_secrets` |
| `serde` / `serde_json` | Event types, lock holder, recordings |
| `ring` | SHA-256 for approval hashes and lock names |
| `unicode-segmentation` / `unicode-width` | Bounded tool titles |
| `tracing` | Debug note for dropped session events |
| `anyhow` | Recording errors |
| `libc` (Unix only) | `flock`, `geteuid`, open flags |
| `tempfile` (dev only) | Filesystem tests |

```
frontend / driver                       repl-core
  user input  -- CoreInput::Cmd ------>  ReplCore
  agent stream - CoreInput::Session -->    |-- TranscriptReducer
  timers ------- CoreInput::Timer ---->    |-- ApprovalQueue
                                           '-- slash registry
              <------- Vec<Effect> ------
  (send prompt, cancel, reply approval, run slash, start timer, persist, emit)
```

## 3. Layers / Module Map

| Path | Responsibility |
|---|---|
| `src/lib.rs` | Module declarations and re-exports. |
| `src/api.rs` | Boundary types: commands, session events, inputs, effects, UI events/intents, transcript ops, catalog, status. |
| `src/core.rs` | `ReplCore` state machine, queueing, cancellation, pickers, snapshots. |
| `src/reducer.rs` | `TranscriptReducer` and `strip_controls`. |
| `src/slash.rs` | `SlashSpec` registry, `parse_slash`, help text, `CompletionProvider`/`SlashCompleter`. |
| `src/approval.rs` | Hash-bound `ApprovalQueue`, `ApprovalView`, `sha256_hex`. |
| `src/lock.rs` | `SessionLock` (advisory `flock`). |
| `src/confiner.rs` | `PathConfiner`. |
| `src/record.rs` | `EventRecorder` (`.mhrec.jsonl`), `read_recording`, `export_cast`. |

## 4. Core Flow

### State machine
Public states: `Idle`, `Streaming`, `AwaitingApproval` (turn with pending approvals), `Cancelling`.

```
             Submit (prompt)
   Idle ------------------------> Streaming <---> AwaitingApproval
    ^                              |    |              |
    |   TurnEnd/Error/Interrupted  |    '--- Cancel ---'
    |<-----------------------------'             |
    |       ack, or 5 s timer                    v
    '--------------------------------------- Cancelling
```

- **Submit** trims the line, emits `HistoryAppend` + `PersistHistory`, then applies the command's
  `BusyPolicy`: `Immediate` runs now, `QueueUntilIdle` queues (max `QUEUE_CAP = 8`), `Reject`
  refuses with a notice. Plain prompts are queued; unknown `/command` is an error never sent to the
  agent; `!cmd` is `/shell cmd`.
- **Cancel** (only during a turn) emits `CancelTurn`, denies every pending approval, closes open
  blocks as interrupted, dismisses pickers/diffs, drops the queue with a notice, and starts a
  `CANCEL_DEADLINE_MS` (5000 ms) timer; if the agent never acknowledges, the timer forces `Idle`.
- Session events for another turn are dropped. An approval request for a non-live turn is answered
  with `Deny`. A turn ending with approvals still pending denies them. On going idle, queued lines
  run until one starts a new turn.
- `handle` emits `Status` whenever status changed; `busy`/`queued` are core-owned and override
  `SetStatus`. `snapshot` returns state, turn, blocks, status, catalog, approvals, queue.
- **Local slash handling:** `/help`, `/clear`, `/debug`, `/open`, `/diff`, `/replay`, `/servers`,
  `/recordings`, and argument-less `/shell` become transcript ops or `UiIntent`s. Argument-less
  `/backend`, `/model`, `/mode` open a picker when the catalog has choices; the `PickResult`
  (matched by `pick_id`) is re-dispatched as a command. Everything else becomes `RunSlash`.

### TranscriptReducer
- Append-only `TranscriptOp`s (`Append`, `Delta`, `UpdateTitle`, `Finish`, `Clear`); every
  `Append` gets exactly one `Finish`.
- Assistant/thought text streams live; an unbalanced code fence is closed before the block
  finishes. Tool output is held until the tool ends, then wrapped in a backtick fence longer than
  any run inside it; held output is capped at 1 MiB per call with a truncation note.
- Control characters other than newline/tab are stripped; tool titles flatten to one line of
  ≤120 columns. At most 5000 blocks are retained (oldest finished first). Closed turns ignore
  later events. Output is invariant to stream chunking.

### Slash registry & completion
`SLASH_COMMANDS` is the single registry for parsing, help, completion and the frontend catalog.
Each `SlashSpec` has name, aliases, usage, help, `BusyPolicy`, `ArgKind`. A spec only declares a
command; the driver implements everything delivered as `RunSlash`.
`CompletionProvider::complete(line, cursor, catalog)` returns the byte range to replace and
candidates (command names, backends, models, reasoning, modes, sessions, roles, or fixed words per
`ArgKind`). For paths it returns `path_prefix`, leaving filesystem completion to the driver. The
cursor is clamped to a char boundary.

### Hash-bound approvals
- `ApprovalView` carries id, tool, summary, optional `diff_hash`, optional `diff_path`. Pushing an
  existing id replaces it in place.
- `decide(id, shown_hash, decision)` succeeds only if `shown_hash` equals the pending hash exactly
  (both absent when there is no diff). Errors: `Unknown`, `StaleHash`, `NothingToEdit`
  (`AllowEdited` without a diff).
- After `StaleHash` the request stays pending and the core re-emits `ApprovalRequested`. Decisions:
  `AllowOnce`, `AllowSession`, `AllowEdited { content }`, `Deny`; whether edited content reaches
  the agent is the driver's concern. Expiry and queue limits are also driver concerns.

### SessionLock
- Prevents two frontends from writing one session using non-blocking exclusive `flock`.
- Directory: `$XDG_RUNTIME_DIR/mini_harness/locks`, else `~/.mini_harness/locks`; `0700`, a real
  directory owned by the current user.
- File name: first 16 hex digits of SHA-256 over `server_url NUL session_id`; `0600`, `O_NOFOLLOW`,
  regular file only. It records the holder's PID and frontend name. Released on drop; the file is
  never unlinked (unlinking would allow two holders on different inodes). Non-Unix → `Unsupported`.
  The lock is advisory.

### PathConfiner
`resolve` canonicalizes a path against the workspace root (resolving symlinks and `..`), requires a
regular file of ≤50 MiB, and classifies it `InsideWorkspace`/`OutsideWorkspace`. It does not deny
outside paths; the caller decides. The result is a point-in-time check, not an open handle.

### Recording & export
- `EventRecorder::create` makes a new `0600` file and refuses to overwrite or follow a symlink.
  Each line is `{"t": seconds, "event": ReplEvent}`.
- Delta text is held until a complete line (and a closed private-key block) so secrets split across
  chunks can be redacted. Held text over 256 KiB is written regardless. All string values are
  redacted.
- `finish` flushes held text; dropping without it loses partial lines.
- `read_recording` enforces the shared `.cast` size limit.
- `export_cast` renders events deterministically as asciicast v2, removing control sequences and
  emitting a `prompt` marker per user block.

## 5. Invariants

- The state machine performs no I/O.
- No approval is accepted unless it matches what was shown.
- Cancellation, turn end and late requests never leave the agent waiting on an approval.
- Events from a stale turn cannot alter the current transcript.
- Every transcript block that opens also finishes.
- Queue, block count, tool output and recording input are bounded.

## 6. Testing

`cargo test -p repl-core`: unit tests across `core` (queue/policies/cancel/stale hash), `reducer`
(split invariance, fences, caps), `record` (round trip, split-secret redaction, no overwrite),
`slash` (registry, parsing, completion), `approval`, `confiner`, `lock`.
