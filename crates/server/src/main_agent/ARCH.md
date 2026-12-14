<!-- synced_at: 5c1165e -->
# Main Agent internals

[Server architecture](../../ARCHITECTURE.md) · [Main Agent API](API.md#main_agent)

## Turn and approval flow

`MainAgentHub` composes one persistent `AdminAgent` with `AdminToolPolicy::main()`. It broadcasts its own redacted events and never subscribes to `admin_events_tx`. The turn mutex is non-reentrant. Pre-turn checks belong in `start_turn`, so an internal turn never reacquires that lock through a public prompt entry point. RAII finalization clears busy state. Clean RPC or policy errors preserve the live ACP session when the connection is healthy.

## Queue, steer and interrupts

Busy prompts are no longer rejected: `prompt`/`prompt_with_mode` enqueue into the shared `AgentInbox` (persisted to `inbox.json` under the store root when a root is configured and reloaded on startup; memory-only servers stay in memory) and return `PromptOutcome::Queued { id, position, kind }`. Per-message routing metadata (principal, source, reply chat, attachments) stays in memory. After `turn_done`, a detached task outside the turn mutex drains the inbox: multiple messages merge with `[queued i/n from=...]` headers and one continuation turn runs; cancelled turns skip draining unless `interrupt()` set `interrupt_pending`. `steer()` enqueues a `Steer` item that is injected as `<queued_messages>` into the next tool result (and read by the `inbox` tool); `interrupt()` promotes the message to the front as `Queued` with an `[interrupt ...]` header and cancels the running turn so the post-turn drain starts it in the same session. Every inbox change persists, updates `MainStatus { queued, queued_items }` and publishes a `queue_updated` event `{ queued, items }`. `queue_list`, `queue_clear` and `queue_drop` back the HTTP `/api/main/queue` endpoints. Notify Telegram chats never reach the inbox.

Modes are `ask`, `auto-safe`, `auto-all` and `full-auto`. A live mode change rechecks outstanding approvals and emits `mode_changed`. The resolver must meet the approval's required level. Ordinary auto-all keeps human gates on protected operations including provision, update requests and token operations. An Admin enables full-auto through Telegram private Admin step-up or a bearer `PUT /api/main/mode` with `{"mode":"full-auto","confirm":"full-auto"}`. Full-auto can resolve Main Agent and Middle Manager tool and worker approvals automatically, including scope requests. Restart drops `auto-all` and `full-auto` to `ask`. A dropped agent session also downgrades these modes.

## Delegation, projects and memory

- **Handoffs** (`workflow.rs`): the executor for the Sans-IO `workflow_core::WorkflowRegistry`. Handoffs persist under `handoffs/`, design-loop state under `designs/<id>/`, and a project may have only one active handoff.
- **Completion trigger** (event-driven, no polling): when a handoff reaches `done` or `failed`, the hub publishes `handoff_done` and `report_completion` starts a Main Agent turn that reports the result once the agent is idle. Adopted designs are reported through `PromptMain` instead.
- **Tools & Session Resilience** (`tools.rs`, `admin/agent.rs`): MCP tools whose origins, permissions, escape policies and design targets are never taken from model arguments. Internal orchestration/knowledge tools (`knowledge`, `main_memory`, `diagnostics`, `skill_read`, `bug_report`, `schedule`, `handoff`, `project` except `archive`, `telegram` reads/`notify`) run autonomously with audit trails. Non-admin ACP permission blocks are audited as `admin_agent.acp_blocked` without secrets. Clean non-broken RPC/policy errors preserve the live ACP session, and `run_turn` uses an RAII finalization guard so failed turns cannot stall `busy`.
- **Knowledge Base** (`knowledge/`): FTS5 project knowledge base with autonomous access for Main Agent and project Middle Managers (`manager_knowledge_call` / handoff ingest), server-derived attribution (`added_by`, `author_role`, `updated_by`, `updated_role`, timestamps), structured `wiki_links` + inline `[[slug]]` references with backlinks and cycle-safe traversal, idempotent SQLite schema migration, `<data source="knowledge">` framing, and metadata-only audit logs.
- **Schedules** (`schedule.rs`): one-shot and recurring Main Agent prompts in `schedules.json`.
- **Skills** (`skills.rs`): `main:` skills (`<data>/main_agent/skills/`, Main Agent only, never sent to a worker) and `project:` skills (`<data>/projects/<id>/skills/`, pushed only with that project's tasks).
- **Store** (`store.rs`): owner-only, symlink-refusing storage for history, memory, the handoff ledger and design artifacts.

The project registry stores worker directory ownership and human-authored permissions and escape policy in `projects.json`. A human controls outside-workspace permission through its dedicated setter. The worker still enforces its own flag and the account-directory hard-deny. The option can permit an L2 auto-grant during scope triage. L3 still requires human approval and scope-path deny rules apply.

The provision broker persists requests in `provision.json`. Agents request enrollment and humans decide it. An Admin bearer caller claims the newly minted activation secret for one worker or one reactivation. Legacy batch requests remain readable and unclaimable. Persisted records, events and audit omit the secret itself.

Role candidates are human-owned and kept under the Main Agent data area with owner-only permissions and WorkspaceGuard write protection. Schedule, skill and history persistence use owner-only storage. Treat handoff text, skills and knowledge content as untrusted even when they came from an approved project.
