# Architecture Plan: Server Main Agent, Project Middle Managers & Scoped Escalation

> **Status: Historical Plan** — This architecture plan has been implemented (and extended with `MainApprovalMode::FullAuto` and immediate approval cards). See [`architecture.md`](../architecture.md) and [`crates/server/architecture.md`](../crates/server/architecture.md) for the current implementation.

> **Status:** 📋 **Planned** (2026-12-07). Tracked in [`TODO.md`](../TODO.md).
> **Reviewed with:** `claude/opus` (Claude CLI `--model opus --permission-mode plan`, read-only workspace inspection). Every seam below was verified against the current tree.

## Context

`mini_harness` already has the parts for a hierarchical orchestrator, but they don't connect yet:
- the server's `AdminAgent` is single-session and in-memory, and it is tied to the Web UI;
- fleet tasks run in the worker's whole `--cwd`, with no project subdirectory;
- `WorkspaceGuard` scope is all-or-nothing (`allow_outside: bool`);
- subagent permission prompts are **silently dropped** (`subagent.rs:1172`).

The target design splits cleanly into two paths:
- **Path 1 (Orchestrator):** a persistent server Main Agent (with isolated memory/history) that delegates development work to per-project Middle Managers on workers.
- **Path 2 (Standard Harness):** the unchanged standalone `agy`-CLI style harness (REPL / Neovim UI), optionally backed by a remote ACP connection on the server.

Agents can step outside their assigned project **only** through explicit, narrow, time-boxed grants that escalate up the agent hierarchy to a human. The design also leaves a clean Sans-IO seam for a later **Design Loop**.

---

## 1. Goal & Dual-Path Topology

```text
PATH 1 — Orchestrator (server-hosted Main Agent)
 Telegram ─┐                     ┌────────────── server :7878/:7879 ──────────────┐
 Web UI ───┤  main/* (ctl RPC,   │ MainAgentHub  (<data>/main_agent/)             │
 REPL ─────┤   SSE, TG bridge)   │   ├─ own history + memory + handoff ledger     │
 Neovim ───┘ ───────────────────►│   ├─ tools: fleet, project, ask_human, (subagent)
                                 │   └─ WorkflowRegistry (direct | design_loop)    │
                                 │ ProjectRegistry (<data>/projects.json)          │
                                 └───────────────┬─────────────────────────────────┘
                                   fleet/run_task {subdir, resume_session, scope_grants}
                                                 ▼
                       worker --cwd /srv/work   (host sovereign ceiling)
                         └─ /srv/work/projA  ← Middle Manager (persistent ACP session)
                               └─ subagents (coder/reviewer/tester) via subagent_broker

PATH 2 — Standard harness (agy-CLI style)       — unchanged UX
 mini_harness [REPL|-p] / mini_harness ui  ── local AcpSession ── local backend
 mini_harness connect HOST / ui --connect HOST ── server ACP slot (remote.rs), tools
                                                  still run locally under the client guard
```

- **Path 2 stays untouched.** Verified in `crates/server/src/remote.rs:64-68,825`: the server runs the remote ACP backend in a *neutral dir* (`resolve_scoped_neutral_dir`) and rewrites `cwd`. Harness tools are proxied back to the client over MCP, so the **client's** `WorkspaceGuard` and permission mode stay authoritative.
- **Path 2 gap:** Neovim needs `ui --connect HOST` parity with the REPL `connect`. `client/src/repl.rs:1855` already threads `remote_addr`. Path 2 sessions live in the local `HistoryStore`; the Main Agent never reads them.
- **Path 1 is new.** One Main Agent "brain" lives on the server. Every frontend is a *view* attached to it, not a separate agent.

---

## 2. Core Architectural Decisions

| # | Decision | Rationale (verified against code) |
|---|---|---|
| **D1** | **New `MainAgentHub` (`crates/server/src/main_agent/`) that composes, rather than mutates, `AdminAgent`.** It reuses the ACP/MCP-bridge machinery on the server's **local ACP slot** under a new `AdminToolPolicy::main()`: exposes `admin_tokens list` only (no create/rotate/freeze/revoke), plus `provision`, `enable_ask_human=true`, `seed_autoapprove_setting=false`, `source_tag="main"`. `MainAgent` never prompts `AdminAgent`; `AdminAgent` stays the Web-only admin assistant. | `AdminAgent` (`admin/agent.rs:187`) holds a single in-memory `session`, an event ring and approvals. It is already instantiated per use (`new_for_telegram`, :246), so a third policy variant fits. Without token creation, the Main Agent can never reach `emit_secret` / `admin_events_tx`, and keeping `AdminAgent` separate avoids single-session collisions and two-hop confused-deputy prompt injection. |
| **D2** | **Isolated persistent store `<data>/main_agent/`** (history JSONL, `MEMORY.md` + `memory/*.md`, `handoffs/*.json`). | Today `AdminAgent` keeps no history, and the worker uses `HistoryStore::default_store()` (`harness-agent/src/history.rs:67`), which is user-global. `HistoryStore::new(dir: PathBuf)` already exists (`history.rs:85`), so Main Agent sessions can be pointed directly at `<data>/main_agent/history` and never mix with local or worker sessions. |
| **D3** | **One brain, many views.** A single active Main Agent thread with a single-writer turn lock; frontends attach read-mostly, and approvals are RBAC-checked. | Mirrors `AdminAgent.busy` + `ChatBusy` in `telegram/session.rs:24`. Avoids N divergent conversations. Optional named threads (`/thread new`) go in Faz 4b. |
| **D4** | **`RunTaskParams.subdir: Option<String>`** plus a `WorkerCapabilities.subdir` flag. The worker resolves it through `guard.resolve_existing` and requires a directory. | `RunTaskParams` (`harness-core/src/fleet/proto.rs:364`) has no cwd today. `execute_fleet_task` (`worker.rs:3676`) hard-codes `cwd: rt.guard.root()`. `session_in_worker_cwd` (:3318) must check the *effective* cwd. |
| **D5** | **Replace boolean scope with `ScopeSet`** (primary root + attenuable, expiring `ScopeGrant`s) inside `WorkspaceGuard`. `allow_outside` stays only for the local Path 2 CLI flag. | `WorkspaceGuard` (`harness-core/src/tools/mod.rs:72`) is `{root, allow_outside}`. `ensure_within_root` (:190) is the single choke point, and shell confinement keys off `allow_outside()` (`shell.rs:159,596,628`). |
| **D6** | **Capability attenuation.** A parent can delegate only a subset of its *own current* scope. Anything wider escalates upward; an LLM never mints scope it does not hold. | Subagents already build `sub_guard = WorkspaceGuard::new(cwd, guard.allow_outside())` (`subagent.rs:815`), which inherits but cannot widen. Generalize that rule. |
| **D7** | **Escaping the worker root needs both the worker host's local ceiling and a server-signed `TaskLease` v2 with a path scope, approved by a human.** Never auto, never LLM-approved. | The `TaskLease` (`harness-core/src/lease.rs:27`) machinery already exists: Ed25519 signatures, task binding, monotonic deadline, `max_uses`, audit chain, `end_task` revocation. It lacks a path field, so add `scope` under a new `MHLEASEv2` sign domain. Worker `grant_lease` (`policy_gate.rs:566`) already enforces "policy ceiling first". |
| **D8** | **Fix the dropped subagent permission prompt.** `HarnessEvent::PermissionPrompt` is ignored in `subagent.rs:1172`, so in `ask` mode a subagent's prompt is never answered. Route it to `broker/escalate`. | This is a correctness bug and the natural hook for hierarchical `ask`-mode escalation. |
| **D9** | **Escalation transport reuses existing channels.** Inside a process tree: `broker/escalate` on the existing broker socket (token auth, `subagent_broker.rs:561`). Worker → server: the existing `fleet/permission_request` (`worker.rs:3857`, server `fleet/server.rs:5228`), extended with `kind:"scope"`. Server → human: the existing approval queues (Web, Telegram `interact.rs` nonces, nvim approvals). | Adds no new listener or auth surface. The server request guard already allows only `fleet/permission_request` from workers (`server.rs:3159`). |
| **D10** | **Workflow seam is a Sans-IO state machine** (`trait Workflow` in pure crate `crates/workflow-core`) driven by the hub (Path 1) or local executor (Path 2) and persisted in workflow state. | Same pattern as `repl-core::ReplCore` (returns `Vec<WorkflowStep>` effects, zero I/O/tokio), so `"direct"` and `"design_loop"` share one deterministic core. |
| **D11** | **Provisioning is a deterministic, secret-blind `ProvisionBroker` (`crates/server/src/provision.rs`).** `MainAgent` requests, a human approves, and the secret is minted only at claim time over a secret-capable HTTP channel (`ClaimChannel` has no Telegram variant). Single-machine `Worker` tokens use `ttl ≤ 3600`, `max_uses=1`; multi-machine `WorkerBatch` (`max_uses: 1..=50`, `ttl ≤ 90d`) requires forced `require_approval=true`, single active batch cap, and Web Admin + fresh step-up claim. Origin is server-attached, and no LLM makes authorization decisions. | `deliver_created_token_for_agent` auto-revokes if `admin_events_tx` has no Web Admin listener; routing secrets through `MainAgent` or prompting `AdminAgent` would break `admin_events_receiver_count()==0`, leak secrets into `<data>/main_agent/history` + `MEMORY.md` + Telegram, or turn an LLM into a prompt-injectable authorization engine. |
| **D12** | **Design Loop is artifact-centric, not chat-centric.** Single non-voting Chair-edited living draft (`draft_vN.md`) + deterministic harness-owned issue ledger + validated `design_review` tool votes bound to draft SHA-256; final `ARCHITECTURAL_PLAN.md` = approved RC draft verbatim + generated Design Record appendix. | Prevents `O(N·R²)` context blow-up, sycophantic `<ok>` text, lost objections, and un-voted final rewrites. Full spec: [`design_loop_plan.md`](design_loop_plan.md). |
| **D13** | **Role-isolated skills: trust from location, index-only injection, lazy `skill_read{id}`.** Five tiers (`Main`, `Project`, `ManagerRepo`, `User`, `Repo`) with namespaced IDs; operator tiers live under `<data>/` and are pushed down only; worker/repo-writable tiers never travel upward and are framed as untrusted data. | `primer.rs` already establishes deterministic, symlink-refusing, cacheable prefixes; `role_directive` (`subagent.rs:965`) is the per-role injection point; `SCOPE_REQUEST_TOOL`-style gated tools give a precedent for a tool offered only when meaningful. Keeping all code in `harness-agent` preserves `worker-lite` isolation via worker's `acp` feature. |

---

## 3. Server Main Agent & Isolated Memory/History

**Types** (`crates/server/src/main_agent/{mod,store,attach,tools}.rs`):

```rust
pub struct MainAgentHub {
    agent: Arc<AdminAgent>,              // built with AdminToolPolicy::main()
    store: MainAgentStore,               // <data>/main_agent/, 0700 dir, 0600 files, symlink-refusing
    projects: Arc<ProjectRegistry>,
    workflows: WorkflowRegistry,
    handoffs: Mutex<HashMap<HandoffId, HandoffRuntime>>,
    views: broadcast::Sender<MainEvent>, // redacted only — derived from agent.events_tx
}
```

- **History and resume:** each turn is appended to `<data>/main_agent/history/<thread>.jsonl` through `HistoryStore::new(<data>/main_agent/history)`. On start or `/resume`, the hub uses `session/load` (native) or a primer replay (`harness-agent/src/primer.rs`) into a fresh ACP session.
- **Memory:** `MEMORY.md` is an index plus one fact per file, injected as a *data block* inside the system directive (`ADMIN_SYSTEM_DIRECTIVE`, `agent.rs:47`). It is written only through a `main_memory` MCP tool with size caps (64 KiB total, 4 KiB per entry). Memory is redacted with `harness_core::fleet::redact` before persisting.
- **Secret isolation:**
  - `MainAgentHub` never calls `subscribe_for(...admin...)`.
  - Its tool policy exposes `admin_tokens list` only (excludes `create`/`rotate`/`freeze`/`revoke`).
  - A test asserts `agent.admin_events_receiver_count() == 0` for its lifetime, the same check as Telegram Faz 5.
  - No `MainAgent` tool result or event ever contains a secret; enforced by a test that runs the full provision flow and checks that history JSONL, `MEMORY.md`, and `events_buf` contain no `mht_`.
  - The `main` ctl token scope cannot claim provisioning secrets; claiming always goes through authenticated Admin HTTP (`POST /api/provision/:id/claim`).
- **Frontend attachment:**

| Frontend | Transport | Auth |
|---|---|---|
| Web UI | new `/api/main/*` + SSE `main` stream (`MainAgentView.vue`) | session + RBAC; prompt ≥ `operator`, approvals per `required_level` |
| Telegram | `TelegramHub` routes natural-language DM / `@bot` / reply directly to `MainAgentHub::prompt` (when `telegram.route = "main"`). **Minimal Telegram commands:** do NOT add `/design`, `/provision`, `/handoff`, etc. — the user talks naturally to `MainAgent`, and Telegram only keeps inline Approve/Deny/Cancel buttons (`interact.rs`) + minimal `/status`, `/approvals`, `/cancel`. | existing `Admin` role check; still no `admin_events_tx` |
| REPL | `mini_harness main [HOST]` → `ctl_hello` → `main/attach`, `main/prompt`, `main/cancel`, `main/approve`, `main/history`; server pushes `main/event` | `ctl` token with new scope `main` (in `fleet/tokens.rs`) |
| Neovim | `ui --main HOST` → `nvim_bridge` tab kind `main` (renders `main/event` through the existing `TranscriptReducer`) | same ctl token, passed via the existing 0600 temp-file path (`admin_http.rs`) |

- **Audit:** every prompt and approval goes to `AuditActor::new("main").token(...)` with the source frontend tag.

### 3.1 Machine Provisioning (`ProvisionBroker`)

`MainAgent` initiates new worker setup without ever holding, seeing, or authorizing token secrets (and without prompting `AdminAgent`):

```rust
// crates/server/src/provision.rs (<data>/provision.json, 0600 atomic via store_util)
pub enum ProvisionKind {
    Worker { profile: Profile, tags: Vec<String> },
    WorkerBatch { profile: Profile, tags: Vec<String>, max_uses: u32 }, // 1..=50, ttl <= 90d, forced require_approval=true, <=1 active batch, Web Admin + fresh step-up claim only
    Reactivate { worker_id: String },
}
pub enum ClaimChannel {
    WebSession { step_up_fresh: bool },
    AdminBearer, // no Telegram variant; no `ctl` `main` scope
}
pub struct ProvisionRequest {
    pub id: String,              // prov_<n>
    pub kind: ProvisionKind,
    pub name: String,
    pub ttl_secs: u64,           // clamped 300..=3600 (default 900)
    pub origin: Origin,          // { frontend, principal_id, level } — server-attached, never from LLM args
    pub note: String,            // untrusted, <=256B, shown quoted
    pub params_hash: [u8; 32],   // SHA-256(canonical kind+name+ttl+tags); approval binds to it
    pub status: ProvisionStatus, // pending_human -> approved -> claimed -> bound{worker_id} | denied | expired | cancelled
    pub created_at: u64,
    pub expires_at: u64,         // request TTL 15 min
    pub token_id: Option<String>,
}
```

- **Main Agent MCP tool `provision`:**
  - `request{kind:"worker"|"reactivate", name, profile, tags, ttl_secs, note}` → returns `{id, status:"pending_human", expires_at}` (no token minted yet; limits: `≤ 3` pending, `≤ 10/day`).
  - `status{id}` → returns `{status, token_id?, worker_id?}` (never a secret).
  - `cancel{id}` → cancels pending/approved request.
  - No `ctl`, `client`, or `admin` variants exist in `ProvisionKind`; for those, `MainAgent` directs the operator to the Tokens UI.
- **Mint-at-claim-time & defense-in-depth:**
  - `claim` (Admin + fresh step-up on Web, or Admin Bearer on CLI/Neovim) mints a one-shot activation token (`max_uses = Some(1)`, `debug_unlimited = false`, `ttl = 300..=3600`, name `prov-<id>`) and builds the install command via a shared `install_command(...)` helper factored out of `handle_install_command` and `/api/enroll`.
  - Requests originating outside Web force `require_approval = Some(true)` so even a leaked install command lands in the pending-worker queue.
  - When a worker activates with token `prov-<id>`, `fleet/server.rs` transitions the request to `bound{worker_id}` so `MainAgent` can report the new worker and assign projects.
- **Delivery per frontend:**

| Frontend | Sees in Main stream | Approve | Get the secret (claim) |
|---|---|---|---|
| **Web** | Redacted `provision_card{id,name,tags,profile,origin,status}` | One button: "Approve & reveal" | `POST /api/provision/:id/claim` (Admin + **fresh step-up**). Shown in a modal from the **HTTP response body**, never via SSE or Main transcript. |
| **REPL** | Same card as text | `/provision approve prov_7` | `/provision claim prov_7` via `AdminHttpClient` (Admin Bearer). Printed straight to TTY, kept out of transcript and history. |
| **Neovim** | Card in `main` tab (`TranscriptReducer`) | Keymap on card | `nvim_bridge` → `AdminHttpClient` claim → ephemeral scratch float (`buftype=nofile noswapfile undolevels=-1 bufhidden=wipe`, `y` copies to `+`). Never logged or written to `chat.lua`. |
| **Telegram** | Card + `[✅ Approve] [❌ Deny]` (`PendingKind::Provision` + existing nonces) | Yes | **Never.** Bot replies: *"Approved. Claim at `<web>/provision/prov_7` or `/provision claim prov_7` within 15 min."* |

- **Audit events:** `provision.request`, `provision.approve`, `provision.deny`, `provision.claim`, plus existing `token.create` and `auth.worker activate` linked via `prov_id`.
- **Future Phase 4d (`worker --pair`):** Device-code pairing (`mini_harness worker --server HOST --pair` displaying a short code + host-key fingerprint, approved from Telegram, credential delivered over the worker's own TLS connection) enables zero-secret phone-only provisioning.

---

## 4. Project Registry & Middle Manager Lifecycle

**Schema** (`<data>/projects.json`, written atomically through `store_util`):

```rust
pub struct Project {
    pub id: ProjectId,                    // [a-z0-9-]{1,48}
    pub name: String,
    pub worker_id: String,
    pub subdir: String,                   // relative, no "..", no abs; validated server- AND worker-side
    pub manager: ManagerSpec,             // backend, model, reasoning, role (roles.rs), max_subagents
    pub manager_session_id: Option<String>,
    pub permission: ProjectPermission,    // ask | auto-read | auto-all (dangerously_skip_permissions) + optional unattended_until TTL
    pub escape: EscapePolicy,             // §5.2
    pub workflow_default: Option<String>, // "direct" | "design_loop" (later)
    pub created_by: String,
    pub created_at: u64,
    pub status: ProjectStatus,            // Active | Paused | Archived
}
```

- **Per-project `dangerously_skip_permissions` (`PermissionMode::AutoAll`):**
  - Operators can enable per-project autonomous execution (`permission.mode = "auto-all"` / `dangerously_skip_permissions`, optionally time-bounded via `unattended_until`) so trusted dev/sandbox projects run Middle Manager + subagents without interactive tool prompts.
  - **Strict guardrails:**
    1. **Human Admin + fresh step-up/TOTP only:** Editable strictly via Admin API / Web UI; `MainAgent`, `Middle Manager`, and all LLMs are forbidden from enabling or raising `project.permission`.
    2. **Worker host sovereignty ceiling:** Requires explicit worker CLI opt-in (`--allow-project-auto-all` or worker `--permission auto-all`); otherwise the worker clamps the task to its own local `--permission` ceiling (`worker/configure` cannot raise it).
    3. **L0-only blast radius:** Skips tool/edit/shell approval prompts **only inside `project.subdir` (L0)** under `bwrap` confinement. It **never** bypasses L2 project-escape rules, L3 worker-root `TaskLease` v2, `.git/hooks`/`.git/config` protection, credential denylists, or `ProvisionBroker` human approvals.
    4. **Audit & visibility:** Logs `project.permission_changed` and renders a clear `AUTO-ALL / UNATTENDED` badge in Web UI, Neovim, and Telegram status.

- **Worker side (D4):** `execute_fleet_task` resolves `subdir`, builds `proj_guard = WorkspaceGuard::with_scope(subdir_abs, ScopeSet::from(params.scope_grants))`, and uses it for `HarnessConfig.cwd`, the tools, and the session check.
  - `allow_outside_workspace` is **forced false** when `subdir` is set, so a worker-level legacy flag can't leak into project tasks.
  - The Middle Manager needs `subagent` in `advertised_tools`. Gate task-level subagents explicitly with `--allow-task-subagents` (default off for tight blast-radius control, or opt-in per worker).
- **Persistence:** the Middle Manager is a fleet task with `resume_session = project.manager_session_id`. This requires `--history` on the worker, already enforced at `worker.rs:3622`. After each task, the server stores the returned `session_id` (from `fleet/done`). Project memory lives in `<subdir>/.mini_harness/manager/{MEMORY.md,handoffs/}`. It is worker-local, but it is **untrusted** when read back by the Main Agent and is always framed as data.
- **Handoff protocol:**

```text
Main Agent ── tool project.handoff{project_id, title, spec, acceptance[], workflow?} ──► Hub
Hub: create Handoff{id, state=Queued} → workflow.start() → Effect::PromptManager(envelope)
Hub ── fleet/run_task{subdir, resume_session, prompt=<handoff envelope>, scope_grants} ──► worker
worker ── fleet/event (tool_start/end, broker/progress roll-ups) ──► Hub → MainEvent::HandoffProgress (throttled)
Manager final message ends with ```handoff_report {status, summary, changed_files[], tests, open_questions[]}```
Hub parses (strict serde, 32 KiB cap) → workflow.on_report() → Done | PromptManager | AskHuman | NotifyMain
```

- **Main Agent tools:** `project{list|show|create|pause|archive}` (`create`/`archive` need human step-up, `operator` or higher) and `handoff{start|status|cancel|reply}`. The Main Agent never gets raw worker shell access through `project`; it keeps the existing `fleet` tool under its current approvals.

### 4.1 Role-Isolated Skills (Faz 5b)

| Tier | Root | Visible to | Writer | Framing |
|---|---|---|---|---|
| `main:` | `<data>/main_agent/skills/` | `MainAgentHub` only | Operator (Admin + step-up / `serve skills`) | trusted data block |
| `project:` | `<data>/projects/<id>/skills/` → `RunTaskParams.skills` (in-memory, SHA-256 checked) | that project's Middle Manager (+ subagents via `roles`) | Operator (Admin + step-up) | trusted data block |
| `mrepo:` | `<subdir>/.mini_harness/manager/skills/` | Middle Manager, opt-in `project.skills.repo_local` *(off by default; v2 after `repo_pin`)* | repo / agents | `<untrusted_skill>` |
| `user:` | `~/.config/mini_harness/skills/` | Path 2 root + subagents (workers: `--task-user-skills`) | local user | trusted data block |
| `repo:` | `<cwd>/.mini_harness/skills/` | Path 2 after hash-bound trust prompt; worker subagents if `repo_local` | repo / agents | `<untrusted_skill>` |

- **Format:** `SKILL.md` = strict hand-rolled frontmatter (`name`, `description`, `roles?`, `triggers?`, `tools?`, `globs?`, `max_bytes?`) + Markdown; unknown/duplicate keys rejected, no tier/trust key exists. Only `SKILL.md` is read; skills never execute code.
- **Loading:** deterministic `≤ 4 KiB` index placed after the primer and role directive; bodies load only via `skill_read{id}` (`≤ 16 KiB` each, `≤ 64 KiB` per session). Triggers only annotate the index (`[match: ...]`); no path argument exists.
- **FS safety:** per-component symlink refusal, `O_NOFOLLOW`, regular file, `nlink == 1` (blocks hardlinks), size cap before read, SHA re-check on read, `redact_secrets` + control/bidi stripping, frame-tag neutralization (`</untrusted_skill` / `<skill`).
- **Integrity of repo tiers:** `.mini_harness/{,manager/}skills/**` protected from agent writes (`WorkspaceGuard` + `bwrap --ro-bind`); `mrepo:` is hash-pinned by the operator (`project.skills.repo_pin`), and the worker reports only the index hash.
- **Non-leak invariants (tested with canaries):** `main:` content never appears in fleet frames; `mrepo:`/`repo:` content never reaches the server, `<data>/main_agent/**`, or `events_buf`; Project A's pushed skills are invisible to Project B; `skill_read` output never enters `broker/progress`.
- **Injection defense:** skills cannot grant tools, scope, approvals, or permission modes; `skill_read` is absent from `Toolset::DesignReview`; approval cards show `skills_read` provenance.
- **`worker-lite` isolation:** zero skill code in `harness-core` (all in `harness-agent`), `WorkerCapabilities.skills = false`, verified by `cargo tree` and binary string checks.

---

## 5. Controlled Boundary Escape & Hierarchical Escalation

### 5.1 Scope Levels

| Level | Meaning | Who may approve |
|---|---|---|
| **L0** | Inside the requesting agent's own cwd | already allowed |
| **L1** | Inside the parent's scope (for example, a subagent reaching its project root) | the **parent agent** (attenuation, D6) or a pre-delegation at spawn |
| **L2 — project-boundary escape** | Another path *inside the worker `--cwd`* (`projA → projB`) | a project `EscapePolicy` pre-grant (human-authored), **or** a human via escalation. Capped by the worker flag `--max-project-escape=none\|read\|write` (default `none`). |
| **L3 — worker-root escape** | Outside the worker `--cwd` | **human only**, through a signed `TaskLease` v2 + worker `--policy-file` `paths.read/write` ceiling (deny wins) + `allow_scope_leases = true` in the policy. Never LLM-approved, never pre-granted by the project registry. |

### 5.2 Configuration (Flag / Policy / Lease)

```toml
# server: projects.json → escape (edited only via admin API with step-up)
[escape]
mode   = "ask"            # deny | ask | preapproved
grants = [ { path = "../shared-proto", access = "read", ttl_secs = 3600 } ]  # L2 only, relative to worker root

# worker CLI (host sovereignty ceiling — the server can never raise it)
--max-project-escape read        # none|read|write  (L2 ceiling)
--allow-task-subagents

# worker policy.toml (L3 ceiling)
allow_scope_leases = true
[paths]
read = ["/opt/datasets"]
deny = ["~/.ssh", "/etc/shadow"]
```

`ScopeGrant { grant_id, path: canonical PathBuf, access: Read|Write, origin: Parent|Project|Human|Lease, task_id, expires: Instant, max_uses: Option<u32> }`. Grants live in an `Arc<RwLock<Vec<_>>>` shared by the guard and its child guards. They are swept on deadline and dropped on task end, mirroring `LeaseStore::end_task`.

### 5.3 Escalation Protocol

1. **Tool:** a new harness tool `scope_request{path, access, reason, ttl_secs≤3600}`, exposed only when a decider exists. The harness, not the LLM, canonicalizes the path and classifies it as L0–L3.
2. **Inside a process tree:** the subagent sends `broker/escalate{token, task, path_canon, access, level, reason_hash, ttl}` → root broker → `Escalator` of the parent ticket:
   - **L1:** the request is queued as a `pending_escalation` progress item. The parent agent sees it in its `subagent` tool output (`broker/progress`, kind `escalation`) and answers with `subagent{action:"grant"|"deny", request_id}`. The harness accepts `grant` **only if** the path ⊆ the parent's current `ScopeSet`; otherwise it auto-forwards. Parent timeout (default 120 s) → forward upward.
   - **L2/L3**, or a parent with no decider: forward to the **root decider**:
     - local REPL/nvim: the existing approval UI (repl-core `ApprovalQueue`, hash-bound);
     - worker Middle Manager: `fleet/permission_request{kind:"scope", task_id, path_canon, access, level, ttl}`.
   - The same path also fixes D8: an ordinary `ask`-mode `PermissionPrompt` from a subagent uses `broker/escalate{kind:"tool"}` instead of being dropped.
3. **Server:** the `fleet/permission_request` handler (`server.rs:5228`) checks the project `EscapePolicy` and decides:
   - preapproved L2 match → auto-grant;
   - `deny` → reject;
   - otherwise → human approval queue (Web, Telegram buttons, nvim).
   - The Main Agent sees the request and may **annotate or recommend**, but it **cannot approve** L2/L3 (D7).
   - Once approved: L2 → `scope/grant` RPC to the worker (authenticated channel; worker checks `--max-project-escape`). L3 → `lease/grant` with a signed `TaskLease{capability:"files.read|files.write|shell", scope: Some(path)}`.
4. **Grant application:** the worker inserts the `ScopeGrant` into that task's shared `ScopeSet` and audits `scope_granted` in the hash chain. It replies, and the reply propagates down to the requesting subagent's `scope_request` result.

### 5.4 Security Pitfalls & Mitigations

- **Subagent ↔ parent prompt-injection collusion:**
  - a parent LLM can only attenuate (L1);
  - every L2/L3 decision needs a human or a human-authored pre-grant;
  - `reason` is untrusted, so it is shown quoted and truncated, never as an instruction;
  - approvals are bound to the SHA-256 of `{task, path_canon, access, ttl}` and shown with the canonical path computed by the harness.
- **Escalation spam:** ≤ 2 pending and ≤ 10 total per task, with a denial cache per `(task, path)`, and broker budgets stay in force.
- **Symlink and TOCTOU:**
  - grant paths are canonicalized at grant time and must be an existing directory or file that is not a symlink;
  - every access re-canonicalizes through the existing `resolve_existing` / `resolve_for_write` logic (dangling-symlink and `..` tail checks are kept);
  - the bwrap shell gets `--ro-bind` / `--bind` of the **canonical** grant paths only;
  - a shell with active grants fails closed if bwrap is unavailable (env-only fallback forbidden).
- **Over-broad grants:** reject grants that are an ancestor of the worker root, of `$HOME`, or of `/`; that contain worker `protected` paths (`policy_gate.rs:58`); or that fall under `.git/hooks`, `.git/config` or a credential denylist (`~/.ssh`, `~/.gnupg`, `~/.config/mini_harness`, cloud CLI dirs).
- **Worker host sovereignty:** a local flag or policy is always the ceiling. `ManagedWorkerSettings` (`worker/configure`) may **not** raise `max_project_escape`. Signed policy updates still need a strictly increasing serial.
- **worker-lite:** no ACP means no subagents and no `scope_request`. It advertises `scope=false`. Only L3 `files.*` leases over existing file RPCs, under policy, are possible.
- **Memory poisoning:** project and manager memory are worker-writable. The Main Agent treats them as data and never auto-applies `EscapePolicy` changes suggested by an agent; the registry is editable only via the admin API with step-up.
- **Provision spam / approval fatigue:** approval cards are rendered strictly from the server-held `ProvisionRequest` (`params_hash`), never from an LLM summary; `note` is rendered as quoted untrusted text (`≤ 256 B`), capped at `≤ 3` pending and `≤ 10/day`.

---

## 6. Pluggable Loop Seam (Sans-IO `Workflow`)

The trait lives in the new pure crate `crates/workflow-core` (no I/O, no `tokio` — `serde` + `sha2` only), shared by the server hub (Path 1) and the local `mini_harness design` executor (Path 2), following the same Sans-IO pattern as `repl-core::ReplCore`.

```rust
// crates/workflow-core/src/lib.rs — Sans-IO, deterministic, serde-persisted
pub trait Workflow: Send + Sync {
    fn name(&self) -> &'static str;
    fn start(&self, ctx: &WorkflowCtx) -> (Value, Vec<WorkflowStep>);
    fn on_event(&self, state: &mut Value, ev: WorkflowEvent) -> Vec<WorkflowStep>;
}

pub enum WorkflowStep {
    PromptManager(String),
    PromptMain(String),
    AskHuman { ask_id: String, question: String, options: Vec<String>, ttl: Duration },
    RunAgents(Vec<AgentCall>),                                            // concurrent; one AgentResult per call_id
    WriteArtifact { key: ArtifactKey, bytes: Vec<u8>, sha256: [u8; 32] }, // workflow-scoped logical key
    Emit(ProgressNote),
    Wait,
    Done(Outcome),
}

pub enum WorkflowEvent {
    ManagerReport(Value),
    HumanReply { ask_id: String, choice: Option<usize>, text: Option<String> },
    MainNote(String),
    Timeout { now_ms: u64 },
    Cancel,
    AgentResult { call_id: String, now_ms: u64, outcome: AgentOutcome },
    ArtifactWritten { key: ArtifactKey, ok: bool },
}

pub struct WorkflowRegistry(HashMap<&'static str, Arc<dyn Workflow>>); // "direct", "design_loop"
```

- Workflow state is persisted as `Handoff.workflow_state: Value` after every `on_event`; a restart resumes the loop.
- The hub (Path 1) or local executor (Path 2) runs the effects: resolves `AgentTarget::Panelist` from **operator config only**, applies fallback chains, validates output contracts (strict serde, size caps, `call_id` echo), and maps `ArtifactKey` under `<data>/main_agent/designs/<id>/` (or `<cwd>/.mini_harness/designs/<id>/` in Path 2). Workflows never touch the network, filesystem, or clock (`now_ms` arrives in events).
- **`design_loop`** — revision-bound multi-model architecture review with a non-voting Chair (`initiator`: project Middle Manager with its project memory, or MainAgent for cross-project/greenfield; configurable model in Path 2), harness-owned issue ledger, SHA-bound `design_review` votes, and human adoption → Middle Manager handoff. Full spec: [`design_loop_plan.md`](design_loop_plan.md).

---

## 7. Verification Strategy (for Implementation Phases)

- `cargo test -p harness-core` (`ScopeSet`, lease v2 signing/compat), `cargo test -p harness-agent` (`broker/escalate`, attenuation), `cargo test -p worker` (`subdir`, `--max-project-escape`, policy ceiling), `cargo test -p server` (`EscapePolicy`, `main/*`, `ProvisionBroker`, receiver-count test).
- `cargo test --workspace` with `tests/e2e_orchestrator.rs` and `tests/e2e_provision.rs` (features `server`, `worker`, `client`, `admin-web`):
  - `MainAgentHub` `admin_events_receiver_count() == 0` across its full lifetime.
  - `provision` tool outputs never contain `mht_`.
  - Full E2E flow (`Main prompt → provision request → Telegram approve → Web claim → worker activates → status == bound`) leaves zero `mht_` in history JSONL, `MEMORY.md`, and `events_buf`.
  - Claim fails for `Operator`, without fresh step-up, on Telegram (unrepresentable in `ClaimChannel`), on a second claim, or after expiry; single-machine minted tokens are activation-only with `max_uses = 1` and `ttl ≤ 3600` (while `WorkerBatch` enforces `max_uses: 1..=50`, `ttl ≤ 90d`, forced `require_approval = true`, single active batch cap, and Web-only Admin + step-up claim); `MainAgent` calling `admin_tokens create` is rejected.
- `worker-lite` isolation checks from `architecture.md` §6 (expect `scope=false`, no `harness-agent`).
- Manual end-to-end: `serve` + `worker --cwd /tmp/w --history --allow-task-subagents --max-project-escape read`, create project `projA`, then `mini_harness main 127.0.0.1:7878` → handoff → approve an L2 read of `projB` from Telegram/Web, and confirm the grant expires at task end.

## Resolved & Open Decisions

- **Resolved — Main Agent role & backend host:** Main Agent acts primarily as the user-facing assistant across Telegram/Web/REPL/Neovim and runs on the server's **local ACP slot** (same as `AdminAgent`).
- **Resolved — `HistoryStore` root directory:** `HistoryStore::new(dir: PathBuf)` already exists at `crates/harness-agent/src/history.rs:85`, so `<data>/main_agent/history` works out of the box.
- **Resolved — Main Agent token provisioning:** Deterministic secret-blind `ProvisionBroker` (D11 / §3.1) supporting single-machine `Worker` and approval-gated `WorkerBatch`; `MainAgent` never gets `admin_tokens create` and never prompts `AdminAgent`.
- **Resolved — Design Loop Chair & session isolation:** Non-voting `chair = "initiator"` in Path 1 (project Middle Manager with its project memory when project-initiated, or MainAgent for cross-project/greenfield) running in an **isolated snapshot/fork session** so `project.manager_session_id` stays clean and reads only the adopted `docs/ARCHITECTURAL_PLAN.md`; configurable model in Path 2. See [`design_loop_plan.md`](design_loop_plan.md).
- **Resolved — Telegram UX:** Natural-language-first directly with `MainAgent`; no extra slash command bloat (`/design`, `/provision`, `/handoff` omitted) — only inline Accept/Approve/Deny/Cancel buttons plus minimal `/status`, `/approvals`, `/cancel`.
- **Resolved — Per-project `dangerously_skip_permissions`:** Opt-in per project (`PermissionMode::AutoAll`, Admin + step-up only, worker `--allow-project-auto-all` ceiling, strictly confined to L0 `project.subdir` + `bwrap`, never bypasses L2/L3 escapes or provisioning).
- **Future (Phase 4d):** `worker --pair` pairing-code enrollment for zero-secret phone-only Telegram machine onboarding.
