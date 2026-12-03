# crates/repl-core — architecture

Code-grounded overview of the **repl-core** package. Scope:
**crates/repl-core/Cargo.toml** and **src/*.rs**. Cross-crate behavior is
identified as a boundary rather than claimed as code in this crate.

## 1. Purpose & Role in Workspace

**repl-core** is the frontend-independent logic of the interactive REPL: turn
state, prompt queueing, transcript construction, slash-command parsing and
completion, and approval bookkeeping. It also provides three explicit I/O
helpers: session locks, path confinement, and event recording.

**Current adoption:** the Neovim bridge (**client::nvim_bridge**) holds one
**ReplCore** per tab. The terminal REPL (**client::repl**) does not use this
crate yet, although the crate was designed to be shared by both frontends.

**Sans-IO boundary.** **ReplCore::handle** takes a **CoreInput** and returns
**Effect**s for a driver to carry out. The core spawns nothing, awaits nothing,
and touches no terminal, file, or network. There is no **crossterm**, **tokio**,
or **harness-agent** dependency, and the crate root has
**#![deny(clippy::print_stdout, clippy::print_stderr)]**. File I/O is confined
to **lock**, **confiner**, and **record**, which the state machine never calls.

## 2. Dependencies & Boundaries

| Dependency | Use in this crate |
|---|---|
| **harness-core** | **PermissionMode**, **cast** writer/types, **redact_secrets** |
| **serde / serde_json** | Event types, lock holder, recordings |
| **ring** | SHA-256 for approval hashes and lock names |
| **unicode-segmentation / unicode-width** | Bounded tool titles |
| **tracing** | Debug note for dropped session events |
| **anyhow** | Recording errors |
| **libc** (Unix only) | **flock**, **geteuid**, open flags |
| **tempfile** (dev only) | Filesystem tests |

~~~text
frontend / driver                       repl-core
  user input  -- CoreInput::Cmd ------>  ReplCore
  agent stream - CoreInput::Session -->    |-- TranscriptReducer
  timers ------- CoreInput::Timer ---->    |-- ApprovalQueue
                                           '-- slash registry
              <------- Vec<Effect> ------
  (send prompt, cancel, reply approval, run slash, start timer, persist, emit)
~~~

## 3. Module Map

| Path | Responsibility |
|---|---|
| **src/lib.rs** | Module declarations and re-exports. |
| **src/api.rs** | Boundary types: commands, session events, inputs, effects, UI events and intents, transcript ops, catalog, status. |
| **src/core.rs** | **ReplCore** state machine, queueing, cancellation, pickers, snapshots. |
| **src/reducer.rs** | **TranscriptReducer** and **strip_controls**. |
| **src/slash.rs** | **SlashSpec** registry, **parse_slash**, help text, **CompletionProvider** / **SlashCompleter**. |
| **src/approval.rs** | Hash-bound **ApprovalQueue**, **ApprovalView**, **sha256_hex**. |
| **src/lock.rs** | **SessionLock** (advisory **flock**). |
| **src/confiner.rs** | **PathConfiner**. |
| **src/record.rs** | **EventRecorder** (**.mhrec.jsonl**), **read_recording**, **export_cast**. |

## 4. Architecture

### 4.1 Boundary types

| Type | Variants / content |
|---|---|
| **CoreInput** | **Cmd(ReplCommand)**, **Session(SessionEvent)**, **Timer(token)** |
| **ReplCommand** | Submit, Cancel, DecideApproval, PickResult, SetStatus, UpdateCatalog, Clear |
| **SessionEvent** | TextDelta, ThoughtDelta, ToolStart/Delta/End, TurnEnd, Error, Interrupted, ApprovalRequested; each carries **turn** |
| **Effect** | Emit, SendPrompt, CancelTurn, ReplyApproval, RunSlash, StartTimer, PersistHistory |
| **ReplEvent** | Transcript, Notice, Status, Catalog, HistoryAppend, ApprovalRequested, ApprovalResolved, Intent |
| **UiIntent** | OpenPicker, OpenDiff, OpenFile, OpenReplay, TogglePanel, OpenShellTerm, OpenDebug, Dismiss |

Driver contract:

- Effects are carried out in order. A **RunSlash** must complete before the next
  effect starts, because queued commands and prompts rely on that order.
- **turn** is the 1-based ordinal of the **SendPrompt** that started the turn.
  The driver counts them so late events of a cancelled turn can be ignored.

### 4.2 State machine

Public states are **Idle**, **Streaming**, **AwaitingApproval** (a turn with
pending approvals), and **Cancelling**.

~~~text
             Submit (prompt)
   Idle ------------------------> Streaming <---> AwaitingApproval
    ^                              |    |              |
    |   TurnEnd/Error/Interrupted  |    '--- Cancel ---'
    |<-----------------------------'             |
    |       ack, or 5 s timer                    v
    '--------------------------------------- Cancelling
~~~

**Submit** trims the line, emits **HistoryAppend** and **PersistHistory**, then
applies the command's **BusyPolicy**:

| Policy | While a turn is running |
|---|---|
| **Immediate** | runs now |
| **QueueUntilIdle** | queued (maximum **QUEUE_CAP** = 8) |
| **Reject** | refused with a notice saying to wait or cancel |

Plain prompts are queued. An unknown **/command** is an error with a hint and is
never sent to the agent. A **!cmd** line is **/shell cmd**.

**Cancel** (only during a turn) emits **CancelTurn**, denies every pending
approval, closes open transcript blocks as interrupted, dismisses pickers and
diffs, drops the queue with a notice, and starts a **CANCEL_DEADLINE_MS**
(5000 ms) timer. If the agent never acknowledges, the timer forces **Idle**.

Session events for another turn are dropped. An approval request that arrives
for a non-live turn is answered with **Deny**. A turn that ends with approvals
still pending denies them. On becoming idle, queued lines run until one starts
a new turn.

**handle** also emits **Status** whenever status changed. **busy** and
**queued** are owned by the core and override values given by **SetStatus**.
**snapshot** returns state, turn, blocks, status, catalog, approvals, and queue
for a full redraw.

**Local slash handling:** **/help**, **/clear**, **/debug**, **/open**,
**/diff**, **/replay**, **/servers**, **/recordings**, and argument-less
**/shell** become transcript ops or **UiIntent**s. Argument-less **/backend**,
**/model**, and **/mode** open a picker when the catalog has choices; the
**PickResult** (matched by **pick_id**) is re-dispatched as a command.
Everything else becomes **RunSlash**.

### 4.3 TranscriptReducer

- Produces append-only **TranscriptOp**s (**Append**, **Delta**, **Finish**,
  **Clear**). Every **Append** gets exactly one **Finish**.
- Assistant and thought text stream live. An unbalanced code fence is closed
  just before the block finishes.
- Tool output is held until the tool ends, then wrapped in a backtick fence
  longer than any run inside it. Held output is capped at 1 MiB per call with a
  truncation note.
- Control characters other than newline and tab are stripped; tool titles are
  flattened to one line of at most 120 columns.
- At most 5000 blocks are retained (oldest finished first). Closed turns ignore
  later events.
- Output is invariant to how a stream is split into chunks.

### 4.4 Slash registry and completion

**SLASH_COMMANDS** is the single registry for parsing, help, completion, and the
frontend catalog. Each **SlashSpec** has a name, aliases, usage, help,
**BusyPolicy**, and **ArgKind**.

Commands: **/help /backend /model /mode /session** (aliases **/sessions**,
**/resume**) **/compact /settings** (alias **/config**) **/role /subagent
/primer /workers /fleet /ls /read /shell /thoughts /history /status /stats**
(alias **/usage**) **/debug /open /diff /servers /recordings /replay /record
/clear /exit /quit**.

A spec only declares a command; the driver implements everything delivered as
**RunSlash**.

**CompletionProvider::complete(line, cursor, catalog)** returns the byte range to
replace and candidates: command names, then backends, models, reasoning levels,
modes, sessions, roles, or fixed words according to **ArgKind**. For path
arguments it returns **path_prefix**, leaving filesystem completion to the
driver. The cursor is clamped to a character boundary.

### 4.5 Hash-bound approvals

- **ApprovalView** carries id, tool, summary, optional **diff_hash**, and
  optional **diff_path**. Pushing an existing id replaces it in place.
- **decide(id, shown_hash, decision)** succeeds only if **shown_hash** equals the
  pending hash exactly (both absent when there is no diff). Errors are
  **Unknown**, **StaleHash**, and **NothingToEdit** (**AllowEdited** without a
  diff).
- After **StaleHash** the request stays pending and the core re-emits
  **ApprovalRequested**, so the user reviews the new content.
- Decisions are **AllowOnce**, **AllowSession**, **AllowEdited { content }**, and
  **Deny**. Whether edited content can actually reach the agent is decided by
  the driver.
- Expiry timing and queue size limits are also driver concerns.

### 4.6 SessionLock

- Prevents two frontends from writing one session, using non-blocking exclusive
  **flock**.
- Directory: **$XDG_RUNTIME_DIR/mini_harness/locks**, else
  **~/.mini_harness/locks**; **0700**, a real directory owned by the current
  user.
- File name: first 16 hex digits of SHA-256 over **server_url NUL session_id**;
  **0600**, **O_NOFOLLOW**, regular file only. It records the holder's PID and
  frontend name for the error message.
- Released on drop. The file is deliberately never unlinked, which would allow
  two holders on different inodes.
- Non-Unix builds return **Unsupported**. The lock is advisory.

### 4.7 PathConfiner

**resolve** canonicalizes a path against the workspace root (resolving symlinks
and **..**), requires a regular file of at most 50 MiB, and classifies it as
**InsideWorkspace** or **OutsideWorkspace**. It does not deny outside paths; the
caller decides. The result is a point-in-time check, not an open handle. In the
current workspace the Neovim bridge uses it to resolve recordings to replay.

### 4.8 Recording and export

- **EventRecorder::create** makes a new **0600** file and refuses to overwrite or
  follow a symlink. Each line is **{"t": seconds, "event": ReplEvent}**.
- Delta text is held until a complete line (and a closed private-key block) so
  secrets split across chunks can be redacted. Held text over 256 KiB is
  written regardless. All string values are redacted.
- **finish** flushes held text; dropping without it loses partial lines.
- **read_recording** enforces the shared **.cast** size limit.
- **export_cast** renders events deterministically as asciicast v2, with
  control sequences removed from content and a **prompt** marker per user block.

## 5. Public API

**ReplCore** (**new**, **handle**, **state**, **snapshot**, **catalog**,
**completer**), **CoreState**, **CoreSnapshot**, everything in **api**,
**TranscriptReducer**, **ApprovalQueue** / **ApprovalView** / **ApprovalError** /
**sha256_hex**, **SLASH_COMMANDS** / **SlashSpec** / **ParsedSlash** /
**parse_slash** / **CompletionProvider** / **SlashCompleter**, **SessionLock** /
**LockHolder** / **LockError**, **PathConfiner** / **ConfinedPath** /
**ConfineError**, **EventRecorder** / **RecordedEvent** / **read_recording** /
**export_cast**.

## 6. Invariants

- The state machine performs no I/O.
- No approval is accepted unless it matches what was shown.
- Cancellation, turn end, and late requests never leave the agent waiting on an
  approval.
- Events from a stale turn cannot alter the current transcript.
- Every transcript block that opens also finishes.
- Queue, block count, tool output, and recording input are bounded.

## 7. Testing

29 unit tests:

| Module | Count | Coverage |
|---|---|---|
| **core.rs** | 7 | queue cap and order; busy policies; cancel and deadline; stale approval hash; turn error; picker, catalog, and status flow |
| **reducer.rs** | 6 | split invariance; parallel tools; paired append/finish; fence healing; fence length and control stripping; output cap |
| **record.rs** | 4 | JSONL/cast round trip; split-secret redaction; partial-line flush; no overwrite |
| **slash.rs** | 4 | registry completeness; parsing; completion; ranges and cursor clamping |
| **approval.rs** | 3 | SHA-256 vector; stale hash; no-diff requests |
| **confiner.rs** | 3 | inside/outside and symlink escape; non-regular files; size cap |
| **lock.rs** | 2 | contention and release; names, modes, symlink refusal |

Run with **cargo test -p repl-core**.
