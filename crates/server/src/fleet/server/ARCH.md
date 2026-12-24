<!-- synced_at: ed2d2e9 -->
# Fleet server internals

[Server architecture](../../../ARCHITECTURE.md) · [Fleet API](../../../API.md#fleet-and-acp-rpc)

## State and worker lifecycle

`FleetState` owns the configuration and runtime settings, connection registry, audit log, managed tokens, inventory, task history, RMM stores, lease key, `LeaseLedger`, `DispatchRecordStore`, `OriginRegistry`, project registry/gate and live task/approval/exec/shell/tunnel maps. `AdminCore` is a cloneable façade over the same state.

Worker lifecycle in `handle_worker`:

1. protocol-version check.
2. authentication by mode:
   - **activate**: verify an activation token (finite uses, default 1), Ed25519 challenge/response, redeem the token, register/reactivate the identity, optionally mark pending approval.
   - **ed25519 / rotate**: look up the approved worker identity, verify the stored public key and a signed challenge, support key rotation.
   - **legacy**: shared worker token unless disabled by settings/profile; enrollment tokens bind a worker id once; anti-hijack rejects legacy auth for ids bound to Ed25519 identities.
3. per-IP enrollment/activation rate limiting (profile-dependent), inventory/pending caps, and pending approval refusal before token redemption where possible.
4. conflict handling for duplicate worker ids (same nonce or an unresponsive old connection).
5. registration in the connection registry, `RpcClient` spawn, heartbeat monitor (server `ping`, worker `pong`), inbound worker RPC guard (`fleet/permission_request`, `fleet/tg_send`, `fleet/knowledge_call`, `fleet/bug_report`), and notification routing (`fleet/event`, `fleet/exec_out`, `shell/output`, `tunnel/*`, `fleet/task_done`, `worker/interrupted_tasks`, `worker/goodbye`).
6. cleanup on disconnect: remove the worker only if its connection id is current, fail its tasks, drop approvals, close tunnels and shells.

Worker capabilities (`WorkerCaps`) gate prompts, exec streaming, PTY shells, reattach, introspection, remote approvals, sessions, files, upload and confinement. Effective tags are server-side admin tags plus worker hello tags after removals/filtering; selectors and token scopes match those effective tags.

`handle_ctl` authenticates a controller token, registers the connection and serves JSON-RPC requests concurrently. Supported methods include `fleet/list`, `fleet/files_*`, `fleet/exec`, `fleet/tool` (fan-out), `fleet/tool_bound` (single-use bound dispatch restricted to internal server agents), `fleet/prompt` (exactly one worker), `fleet/cancel`, `fleet/approve`, `tunnel/open`, and `main/*` (when the ctl token scope explicitly lists `main`). Scope checks gate the handlers and the security-relevant operations are audited; a controller disconnect cancels its owned tasks and closes its tunnels.

Prompt tasks acquire a global ACP slot (with a queue timeout), create a task entry with a random ticket and `TaskHandle`, call the worker's `fleet/run_task`, stream events to the caller, and append history. Confinement comes from the project record, never from the caller: a confined project is refused (`ERR_DENIED`) on a worker without the `confined` capability, and its `run_task` carries `confined` and the recorded `subdir`, with Git, Podman, the knowledge base and outside-workspace access off; scope requests from its tasks are denied. A file write that names a `subdir` likewise requires `confined`. The ticket can later be claimed by the worker's sidecar to take the already-reserved slot. Permission requests from workers become server-side approvals resolved by an operator/controller or timed out; when `MainApprovalMode::FullAuto` is active, new and pending worker approvals originating from the Main Agent (including `kind == "scope"` requests) auto-allow under the enabler's `AdminPrincipal`, while Admin Agent and ordinary controller approvals still require human resolution. A Main-origin `worker_target` shell call whose approval receipt is `auto:auto-all` or `auto:full-auto` is marked pre-approved while the mode still holds: a worker with `pre_approved_exec` gets `pre_approved` and does not ask again, and under `auto-all` a permission request for that same exec ID, worker and connection (not a scope request) is auto-allowed. A human receipt does not pre-approve. Execs use `fleet/exec_stream` when supported, otherwise fall back to the harness `shell` tool; output is bounded and gaps are reported. `worker_target` performs descriptor-first admission, project confinement, `LeaseLedger` lookup, non-consuming preflight and `harness/tool_call_v1` dispatch (with `await_with_approval_grace` extending `worker_call` deadlines while a worker approval is pending). PTY shells support open/input/resize/ack/close, detach/reattach, read-only shadow viewers and disconnected-worker cleanup.

The worker-map critical sections protect identity and connection ownership. Clone worker and RPC handles before awaiting I/O. Compare the connection ID on cleanup so a late disconnect cannot tear down its replacement. Scope enforcement applies before tool dispatch, and the action for `fleet/tool` follows the requested tool. The separate event broadcast carries alerts, approvals and enrollment notices to consumers such as Telegram. `AdminCore::spawn_expiry_sweep` also refreshes idle provider accounts and runs `agy` session GC every 30 minutes.

## Pairing and delegated work

Device pairing uses TLS and Ed25519 proof of possession. Approval binds the code and key fingerprint in constant time. The pairing code stays out of audit and events. Legacy activation, reenrollment and token TTL handling remain in the token store. The lease signer grants and revokes Ed25519-signed task leases through `worker/lease_grant` and `worker/lease_revoke`. `OriginRegistry` mints single-project opaque `OriginRef` capability handles (2 h hard TTL, 15 min end-turn grace, token bucket and per-chat rate limits) for `fleet/tg_send`, and `fleet/knowledge_call` derives `project_id` strictly from the authenticated `(worker_id, conn_id, task_id, ticket)` `TaskEntry`, refusing confined or unknown projects. `fleet/bug_report` is authenticated the same way and also accepts project-less and confined tasks, since it returns only the bug id. It is rate limited per project (per worker without one; the worker-supplied role only labels the reporter), stores the report for triage, wakes the bug judge and audits `bug.report` without the report text.

`steer_task` shares cancel's authorization and relays `fleet/steer` to the task's worker; Main handoffs and Telegram project turns use it.

Pending approvals and task ownership have separate lifetimes. Task cancel/disconnect closes the task's approvals and the session event stream. Exec stream completion records bounded output plus summary/history. Shell detach keeps a PTY available for reattach, and shadow attach adds a read-only viewer.

## Tunnels and scheduling

`fleet/tunnels.rs` relays bytes between one worker and one authenticated consumer. The worker enforces local port scope and consent. TCP uses a 256 KiB credit window and 16 KiB chunks. A worker may have up to 64 tunnels, with 15-minute idle and 8-hour lifetime watchdogs. Connection loss or credential revocation closes owned tunnels. Open/close audit includes worker, port, counters and duration. The native `fleet forward` command opens tunnels over controller RPC. See [Admin internals](../../admin/ARCH.md) for HTTP list and close operations.

`fleet/scheduler.rs` implements deployment jobs persisted in `jobs.json`:

- job kinds: `exec`, `script`, and `package` (apt/winget/brew; apt install supports a SHA-256 pin).
- schedules: once or a 5-field UTC cron expression (Vixie day-of-month/day-of-week semantics, `7` = Sunday, leap-day search horizon).
- selector matching against approved known workers.
- a persisted offline queue: if a matching worker is offline and `run_if_offline` is set, the slot waits until it reconnects.
- **at-most-once** delivery: the `(idempotency_key, worker, slot)` key is recorded as delivered before the exec is sent; a crash cannot re-run it. A worker returning `busy` is explicitly requeued.
- jobs stop delivering when their managed creator token is no longer active; expires_at drops pending/next runs.
- runs are delivered through `start_exec`, recorded in the job and task history, counted in usage, audited and optionally emitted as webhooks.

The RMM loop calls `run_due_jobs` every 3 seconds.

Runbooks validate placeholders and shell-quote values. The RMM loop updates detailed inventory and hourly usage, processes expiry, and emits alerts. Webhooks validate HTTPS destinations and every resolved address before connecting, use pinned addresses without redirects, allow named operator-configured internal destinations and sign the timestamp and body with HMAC-SHA256. Generic, Slack, Discord and ntfy formats cover worker offline, task failure/interruption, token expiry and high disk usage. Retries use exponential backoff and a bounded dead-letter ring. Public views mask paths and omit the signing secret.

## Audit and persistence

Audit stores redacted actor, target, outcome and detail in owner-only JSONL with bounded error text. Default rotation is 10 MiB with 5 retained files and an in-memory recent ring of 2000 records. Repeated unauthenticated denials are coalesced per IP with a global budget. Retention can prune rotated files.

| Store | Persistent state |
|---|---|
| `tokens.json`, `settings.json`, `serve.toml` | Token status/scopes/TTLs, sparse runtime overrides and startup defaults |
| `workers.json`, `inventory_detail.json` | Known workers, tags, identity/approval state, software/hardware/users |
| `tasks.jsonl`, `tasks/<id>.log` | History and bounded task output; restart finalizes unfinished tasks as aborted |
| `runbooks.json`, `jobs.json` | Saved parameterized commands, jobs, offline queue and delivery ledger |
| `webhooks.json`, `usage.json` | Webhook definitions and hourly RPC/exec/bytes/prompt/cache counters |
| `device_owners.json` | Observed and manually assigned device owners managed by the Admin device-owner store |
| `lease-key.pk8` | Task-lease signing key |

Fleet stores normally derive paths from the configured token store. In-memory fallback and owner-only atomic replacements keep state local. See the admin and Main Agent documents for their own persisted state.

`agents.rs` keeps the last sanitized `fleet/agents` snapshot on the live task entry (same worker connection only) and builds the tree Main Agent -> handoffs -> task agents, with stall flags (300 s idle, 1800 s while a tool runs), for `diagnostics(action="agents")`, Telegram `/agents` and `GET /api/agents`.
