# Repo Backbone Redesign: Central Registries, Shared Traits and Auto-Propagating Features

- **Durum:** açık — **next up** (first job when quotas refresh; `script-tabanli-arac-cagrisi-code-mode.md` follows and builds on it)
- **Tarih:** 2026-12-14
- **Evidence:** [`docs/research/repo-backbone-audit-2026-12-14.md`](../../docs/research/repo-backbone-audit-2026-12-14.md) (read-only audit, file:line references)
- **Related:** `todo/açık/script-tabanli-arac-cagrisi-code-mode.md` (the `mh` module tree and `help()` discovery need exactly the registry described here), `todo/biten/yeni-dokumantasyon-semasi.md` (per-crate `API.md` is where the central types are documented)

> Written in English on purpose (the user allowed it: types, traits and code terms read more naturally). Talk to the user in Turkish.

## 1. What the user means (problem statement)

The user's request (2026-12-14, paraphrased and expanded so nothing is lost):

1. **There is too much repetition in the code.** The same concept — a tool, a backend, an account family, a DTO, an event, a settings field, a file store — is declared again and again in parallel lists, `match` arms, string tables, Rust structs and Lua tables. Each copy is maintained by hand.
2. **Features do not propagate.** When a new feature is added in one place it does **not** automatically appear in the other places that should know about it. Real examples from this repo:
   - Adding the `codex` backend needed a whole extra "slice 3" to update Telegram, Neovim, the former Web UI, and docs; the audit counts **24+ edit sites** for a backend with accounts.
   - `mini_harness -h agent` advertises `subagent(action="spawn")` while the tool only accepts `run` (help text drifted from the dispatcher).
   - The server sends `effective_status` / `expiring_soon` for tokens, but the Rust client type silently drops them.
   - Adding one `read`-like tool touches **9** places (12 with fleet), a Main Agent tool **6**, an admin DTO field **3 types + 2 builders**.
3. **The backbone must be centralized.** Instead of every crate re-describing the same things, there must be **one source of truth per concept**, and every consumer (CLI, MCP, ACP, Main Agent, Telegram, Neovim, docs, help text) is **derived** from it.
4. **Generalize with trait + struct structures so almost every data type is easy to extend.** Concretely:
   - **Inventory and centralize each crate's structs and traits.** Every crate has a clear, documented list of the types and traits it owns (its `API.md`), and nobody else redeclares them.
   - **Localize external types.** A struct that comes from an external crate (e.g. `serde_json::Value` for known payloads, `tokio-rustls` streams, Tokio channels, ACP JSON shapes) is either put behind a **local trait** or **wrapped in a local struct/newtype** and processed through it, so the rest of the code depends on our type, not on the dependency.
   - **Collect the most repeated traits in the core crate** (`harness-core`, or a new tiny `mh-types` crate if a dependency-free boundary is needed), so other crates implement them instead of inventing parallel ones.
5. **Example of the desired outcome:** *every newly added CLI tool automatically shows up for the Main Agent and as an MCP tool* (and in help text, Telegram/Neovim command lists where allowed, docs) — without hunting for the other lists. Adding a backend should be "write the provider + one catalog entry"; adding an API field should mean editing the shared Rust DTO.

**Non-goal / hard constraint:** "automatic" applies to **discovery and description**, never to **authority**. Registry membership grants nothing: each surface keeps its own permission policy (RBAC, approval modes incl. `FullAuto` rules, worker leases, Telegram role/origin rules, `MainAgentHub` never subscribing to `admin_events_tx`, account mutations human-only). A capability appears on a surface only if its descriptor explicitly opts in **and** the surface's policy allows it; every invocation re-checks grants.

## 2. Target design

> **Revised after the Astra + Neon review (§5).** Where §2.2–2.4 below and §5 disagree, **§5 "Agreed revisions" wins**: descriptors are split by execution plane, server ops carry a mandatory fail-closed approval policy, wire DTOs live in a new small crate, and external-type wrapping is limited to stable boundaries.

### 2.1 Principles

- **One descriptor per concept, many adapters.** Data (descriptor structs / static tables) describes *what* exists; small per-surface adapters decide *how* it is shown and *whether* it is allowed.
- **Traits only where behavior varies.** Fixed data → structs/enums/descriptor tables. Substitutable behavior (provider, store, transport, sink) → trait. Do not create traits just to have them.
- **Ownership by crate layer** (respects existing invariants: `workflow-core` zero I/O & zero internal deps; `worker-lite` never depends on `harness-agent`; `worker` builds with `--no-default-features`).
- **Shared wire types.** Server and Rust clients share DTOs. Serialization fixtures pin the JSON shape consumed by the Neovim bridge.
- **Tests enforce the single source.** Every registry gets "inventory" tests: advertised == callable, help == schema == dispatcher, every backend in the catalog appears in every derived view.

### 2.2 Central registries / contracts

| Concept | Single source (owner crate) | Derived consumers |
|---|---|---|
| **Capability / tool descriptor** (`CapabilityDescriptor { id, aliases, summary, input_schema, output_kind, access: ReadOnly/Write/Exec/Privileged, surfaces: bitset{Cli, Mcp, Acp, MainAgent, Telegram, Neovim, Fleet}, approval_hint, executor binding }`) | `harness-core` for workspace tools; `harness-agent` for agent-only tools (subagent, inbox, knowledge…); `server` for privileged Main Agent/admin operations (same descriptor type, server-owned table) | clap subcommand generation or validation, MCP `tools/list`, ACP offers, Main Agent schema + dispatch + prevalidation + required approval, Telegram/Neovim command tables (opt-in), `-h agent` text, `API.md` tool section, future code-mode `mh.*` classes + `help()` |
| **Backend catalog** (`BackendDescriptor { id, aliases, provider: &dyn BackendProvider, models, reasoning_levels, account_family, purposes/eligibility, ui: {label, badge} }`) | `harness-agent` | CLI `--backend` parse/help, role eligibility & normalization, pickers (Neovim/Telegram), settings allowlists, worker probe list, admin model payload, docs |
| **Account family contract** (`AccountFamily` trait: login plan, status check, quota reader, isolation env/mounts, DB codec) | `harness-agent` | account CLI, Telegram account views and Admin HTTP, usage, router, isolation |
| **Public wire DTOs** (admin HTTP, SSE event payloads, fleet public views) | `harness-wire` | server builders, Rust client (`admin_http`, `main_client`), Neovim bridge mappings |
| **Event vocabulary** (`MainEvent` typed payload enum + `Unknown`) | `server` (public projection type in wire module) | SSE, controller JSON-RPC, Rust client parser, Neovim |
| **Settings schema** (role defaults, settings fields with validation + UI metadata) | `harness-agent` settings + server settings | Admin HTTP, Neovim settings, Telegram `/settings`, docs |
| **Shared infra primitives** | `harness-core` | atomic private file write (`write_private_atomic(path, bytes, opts)`), path precedence resolver, JSON-RPC envelope/serialization + typed method descriptor, error taxonomy + redaction at boundaries, retry/backoff delay calc, rotated-file naming |

### 2.3 External-type localization policy

- Keep `serde_json::Value` only where data is genuinely open-ended (tool arguments, schemas, unknown event payloads). Known shapes (tokens, workers, approvals, events) get named DTOs.
- Dependency types that leak across crate APIs (`tokio-rustls` builders/streams via server glob re-export, Tokio channels in escalation, ACP JSON shapes) are wrapped in local newtypes or narrow traits (`TransportStream`, `ProgressReceiver`, …). Deliberate integration points (`harness-diag::build_layer` with `tracing-subscriber`) stay as they are.
- Rule for reviews: a public item in crate A whose signature names a third-party type must either be a documented integration point or be wrapped.

### 2.4 "Most repeated traits go to core"

The audit found 11 `pub trait`s, each with a clear local home (`BackendProvider`, `Escalator`, `KnowledgeSink`, `TgReplySink`, `Closeable`, `Warm`, `CompletionProvider`, `Workflow`, `TelegramCommand`, `GhRunner`, `ServerStream`) — none should move wholesale. What *is* repeated is unnamed behavior: private store load/save, RPC envelopes, descriptor lookups, redact-then-serialize, "list for UI". These become the new core contracts (e.g. `Descriptor` lookup trait for catalogs, `PrivateStore<T>` for load/save with atomic write, `RpcMethod` typed descriptor, `Redacted<T>` serialize wrapper). Exact names are decided in step R0.

## 2.5 User decisions after the review (2026-12-14) — these override §2 and §5 where they differ

1. **Approval as a trait wrapping tool trait objects (trait objects are welcome).** The user's (deliberately primitive) idea, to be refined in S2: tools are `dyn Tool` trait objects, and approval/permission is itself a trait that **wraps** a tool trait object (decorator), so permissions are set by what wraps the tool rather than by name lists scattered across crates. Sketch:

   ```rust
   pub trait Tool: Send + Sync {
       fn meta(&self) -> &ToolMeta;                       // id, aliases, summary, schema
       fn plane(&self) -> ExecutionPlane;                 // Workspace | Agent | Server
       async fn call(&self, ctx: &CallCtx, args: Value) -> ToolResult;
   }

   /// Approval is a trait too; a guarded tool is a tool wrapped by a policy.
   pub trait ApprovalPolicy: Send + Sync {
       /// Fail-closed: unknown action / invalid args / unauthorized target => Err before any approval is created.
       fn classify(&self, ctx: &CallCtx, args: &Value) -> Result<ApprovalRequirement, Denied>;
   }

   pub struct Guarded { pub tool: Arc<dyn Tool>, pub policy: Arc<dyn ApprovalPolicy> }
   impl Tool for Guarded { /* classify -> ask/approve per mode -> recheck live authority -> self.tool.call(...) */ }

   // policies are reusable objects: AutoSafe, AutoAll, PrivilegedAdminOnly, HumanOnly,
   // ByAction(Box<dyn Fn(&Value) -> ...>), WorkerLease(...), ... ; surfaces register Arc<dyn Tool> = Guarded.
   ```

   - A surface (CLI, MCP, ACP, Main Agent, Telegram, Neovim) holds a registry of `Arc<dyn Tool>`; **only `Guarded` tools** may be registered on privileged surfaces (enforced by the registry API / a type like `GuardedTool` that cannot be built without a policy).
   - The `ApprovalPolicy` trait replaces the `AutoAll` denylist and the `None`-for-unknown default (§5 P0); `MainApprovalMode` (`Ask`/`AutoSafe`/`AutoAll`/`FullAuto`) is an input to the guard, not to each tool.
   - Plane separation from §5 stays: `plane()` + surface registration rules guarantee a workspace tool is never executed on the server host; the Main Agent gets workspace tools only through the worker-target adapter.
   - S2 decides between this dynamic (`dyn`) form and the static descriptor tables in §5; the user prefers trait objects.

2. **What "a CLI feature should reach the Main Agent" means.** It was an example of *one shared implementation*, not literally "scan `src/main.rs`": e.g. the `mini_harness account …` subcommand and the Main Agent's account tool should be **the same operation object** (same code, same schema, same output), registered on both surfaces with different policies. The CLI is just another surface adapter over the registry.
   - Security invariant stays: account add/remove/enable/disable/tag/priority/login are **human-only**. The shared `account` operation is registered for the Main Agent with a policy that exposes only read actions (`list`, `usage`, `check`, `role` view) and denies every mutation (`HumanOnly`); the CLI registers the same object with the human CLI policy.
   - Same pattern for other pairs: `tool read` ↔ MCP `read`, `docs check`, `role`/role candidates view, `sessions`, `skills`, `update` (Main Agent: `update_request` policy), `bug` report, `account usage`.

3. **Native clients share Rust DTOs.** `harness-wire` serves the bearer Admin HTTP API, controller RPC, and their Rust clients (`admin_http`, `main_client`, and the Neovim bridge). The Web UI and browser-only endpoints were retired on 2026-12-14. The source is on branch `web`.

4. **Clap strategy (open choice in §5) is decided: Neon's path.** Shared `*Args` structs in `harness-core` with `#[derive(clap::Args, serde::Deserialize, schemars::JsonSchema)]`, flattened into the CLI; per-field `#[arg]`/`#[serde]` attributes cover today's CLI differences. Astra's dynamic clap-builder approach is saved as an idea: [`todo/fikir/clap-dinamik-arac-alt-komutlari.md`](../fikir/clap-dinamik-arac-alt-komutlari.md).

## 3. Steps (revised order after review; each small, independently shippable, gated)

Every step: `cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo check -p worker --no-default-features`, `cargo check -p worker-lite` (standalone, feature unification can hide violations), affected tests (big steps: `cargo test --workspace`), headless Neovim when touched, `mini_harness docs check`. Each step updates its crate's `API.md` and inventory tests **in the same patch** (old R11/R12 folded in). Work is split for 2–3 parallel coders on disjoint files; large analysis goes to a coder middle manager with 4–5 fast subagents.

- [x] **S1 — Drift fixes + independent inventory tests (old R1, ship now, parallel to S2):** `SubagentAction` enum drives subagent schema, dispatcher and `-h agent` (fixes `spawn`→`run`); `architecture.md` backend flag list gets `codex`; Neovim `settings_model.lua` fallback gets `xhigh`. Inventory tests compare **independent expected behaviour** against actual discovery + invocation (not two lists generated from the same table).
- [x] **S2 — Design freeze (approved 2026-12-14: `docs/research/repo-backbone-design.md`, open questions answered with defaults) (old R0):** freeze the `Tool` / `ApprovalPolicy` / `Guarded` trait-object design (§2.5.1) vs static descriptor tables, plane separation, `ExecutionTarget`, `crates/harness-wire`, `schemars` for tool schemas, clap = Neon's shared-`Args` path (§2.5.4), shared CLI ↔ Main Agent operation objects (§2.5.2), surface registration rules; add the boundary rules to `AGENTS.md` now. Output: `docs/research/repo-backbone-design.md`; user approves.
- [x] **S3 — `crates/harness-wire` + `TokenView` pilot (old R2):** new tiny crate (`serde`, `serde_json`; outside worker-lite's dependency graph). Fixtures first (managed, CLI, legacy; absent vs `null`, enum spelling, unknown values), then move public `TokenView` + its value enums and replace client `AdminToken`. Restores `effective_status` / `expiring_soon` in the Rust client. Follow-ups: `CreateTokenRequest`, worker inventory view.
- [x] **S4 — Vertical `read` pilot = architectural acceptance gate (old R3 + R6a):** `WorkspaceToolDescriptor` in `harness-core`; split `CORE_WORKSPACE_TOOLS` (the 5 worker-lite-safe tools) from `subagent`/`fleet`/extra tools in `HARNESS_TOOL_NAMES`; `read` derived end-to-end in CLI, local MCP, ACP (name canonicalization + shared permission classification, Plan mode and child-session restrictions kept), `-h agent`, worker-lite tool list. **Gate:** adding a second read-like tool must need only descriptor + executor; otherwise revise the abstraction before migrating more.
- [x] **S5 — Main Agent reaches workspace tools through an authorized worker (old R5a + R6b — the user's headline example):** a generic server adapter exposes opted-in workspace tools to the Main Agent **only** via `ExecutionTarget::Worker` (validated worker/project, token action checks, availability, path policy, leases, approval, untrusted-output wrapping) — reusing the existing internal `fleet(action="tool")` route, which must itself enforce surface restrictions. Never executes on the server host filesystem. After this, a new workspace tool appears in CLI, MCP, ACP **and** the Main Agent with no server edit.
- [x] **S6 — Remaining workspace tools + agent tools (old R3 rest + R4):** `ls`, `edit`, `search`, `shell`; then `AgentToolDescriptor` for `subagent`, `inbox`, `knowledge`, `tg_reply`, `scope_request`, design, `container`/`web`/`browser` extras; conditional offers stay in `harness-agent`; ACP-only entries vanish at compile time without the `acp` feature.
- [x] **S7 — Server operation registry (old R5b, high scrutiny):** `ServerOpDescriptor` with mandatory `ApprovalPolicy` (no `Default`, `ByAction` for action-sensitive tools); replaces the `AutoAll` denylist and the `None`-for-unknown approval default; `prepare` returns `Result` so unknown actions / invalid args / unauthorized targets fail **before** an approval is created; execution rechecks live authority. Tests: all modes (`Ask`, `AutoSafe`, `AutoAll`, human-enabled `FullAuto` + restart → `Ask`), G11 approver-level, session-epoch, provision broker binding, human-only accounts, token-list-only access, direct hidden calls, alias collisions.
- [ ] **S7b — Dynamic system prompts (new, 2026-12-16 user request):** every hardcoded directive becomes a fixed template plus dynamic fields filled from the registries, e.g. `format!("... Use ONLY your MCP tools ({tools}) ...", tools = main_tool_names().join(", "))`. Targets: `MAIN_DIRECTIVE` (`server/src/main_agent/mod.rs:141`, already stale: lists no `inbox`), `ADMIN_SYSTEM_DIRECTIVE` (`server/src/admin/agent.rs:80`), `PROJECT_MANAGER_DIRECTIVE` (`server/src/telegram/project_route.rs:129`), `MANAGER/ADVISOR/RESEARCH_DIRECTIVE` (`harness-agent/src/tools/roles.rs:587`), `STRICT_TOOLS`/`PLAN_MODE`/`INTERACTIVE_PROGRESS_DIRECTIVE` (`harness-agent/src/acp/mod.rs:42–85`), `ORCHESTRATION_INSTRUCTIONS` (`workflow-core/src/direct.rs:18`, stays I/O-free: fields passed in). Dynamic fields: tool names (S6 descriptors / S7 registry), role names (`role_catalog`), subagent actions (`SubagentAction::ALL`), mode-dependent lines (FullAuto). Rules: the static part stays byte-stable per configuration so ACP prompt-prefix caching still works (build once per session, no timestamps/random); registry-derived text is not untrusted data but operator-controlled names only. Tests: every name in the rendered prompt exists in its registry and every registry entry that should be listed appears (no needle lists). Inventory + 7-slice plan: `docs/research/s7b-dynamic-prompts.md` (slices 1-5 pre-S7, 6 after S7, 7 after S8).
- [x] **S8 — Backend catalog (old R7a):** `BackendProvider` stays authoritative for provider metadata (id, aliases, models, reasoning levels, display name); the catalog adds only eligibility/purposes, account-family link and picker order. Generate `BackendPreset` lookups from one registration table (or a validated ID type); keep `Custom` distinct; role normalization (Gemini→AGY, ClaudeAdapter→Claude) stays separate from aliases. Neovim over the bridge `init`/`settings/get` RPC (no generated static JSON for Lua; Lua fallback minimal). Telegram keeps its `define_commands!` macro and consumes the catalog, not generated command specs.
- [ ] **S9 — Settings schema (new, old §2.2 had no step):** one schema with validation, defaults, reset semantics, editability, applicability and UI metadata; `default_backend` options come from S8; served to Neovim, Telegram `/settings`.
- [ ] **S10 — Typed public events (old R9):** typed `MainEvent` payloads with `Unknown` fallback and the fleet alert projection in `harness-wire`; audience/replay tests first; `MainAgentHub` still never subscribes to `admin_events_tx`.
- [ ] **S11 — Account family contract (old R8, last feature refactor, separate security review):** one `AccountFamily` impl per family (login plan, status, quota reader, isolation, DB codec); Codex confinement (bug 007) and pool tests must stay green.
- [ ] **S12 — Infra primitives (old R10 + R11, independent, can run in parallel anytime):** `write_private_atomic` store by store (fleet `store_util` first; settings, tokens, pending updates separately); path precedence resolver; shared RPC envelope serialization + one typed internal namespace; retry delay helper where semantics match; localize only stable cross-crate leaks (`harness-core::tls` builders + `server::tls` glob re-export, escalation receiver handles). `PrivateStore<T>` / `Redacted<T>` only after several migrations prove a common lifecycle / a tested serialization contract.
- [x] **S12b — Web UI retirement:** done 2026-12-14 — `web/` deleted (kept on git branch `web`), `bun run build` gate and Web-only endpoints removed; admin HTTP/SSE used by the Rust client and Neovim stays.
- [ ] **S13 — Extension recipes & coverage audit (old R12b):** `AGENTS.md` "add a tool / backend / DTO field / server op" recipes; final count of edit sites vs §4 targets.

### Progress notes (branch `redesign`)

- 2026-12-14 S1 done: `SubagentAction` (11 actions) drives dispatcher, error text, schema and `-h agent` (`spawn` → `run`); `codex` in architecture.md, `xhigh` in Neovim fallback; independent inventory tests.
- 2026-12-14 S3 done: `crates/harness-wire` (serde only, absent from worker-lite's graph) holds `TokenView` + value enums with fixture tests; server re-exports; `TokenScope::normalized/allows_worker` became server-side `TokenScopeExt`; client `AdminToken` replaced, so `effective_status` / `expiring_soon` reach the client. **Follow-up:** the client now decodes roles/levels/statuses as enums, so an unknown value from a newer server fails `list_tokens` — consider `#[serde(other)] Unknown` variants (needs server match arms) before mixed-version fleets. `crates/server/src/fleet/API.md` (~2040–2160) still documents the old type locations.
- 2026-12-15 S4a+S4b done (S4 not closed yet): core `Tool`/`ApprovalPolicy`/`Gate`/`Guarded` contracts + guarded registry in `harness-core::tools::contract`; `workspace_tools!` macro with `read` migrated (descriptor drives CLI `tool read`, core MCP schema, tool groups, help; `ReadArgs` = clap + serde + schemars, `deny_unknown_fields`); `CORE_WORKSPACE_TOOLS` split; ACP permission paths unified in `acp/permission_class.rs` (`classify`). Behaviour note: unknown keys in `read` arguments are now rejected ("unknown field") instead of ignored. Remaining for S4: harness-agent MCP list / ACP canonical names / worker-lite list derived from the descriptor, `ls`/`edit`/`search`/`shell` still legacy (S6). Flaky: `tests/e2e_fleet_files.rs:316` (`!dump.contains("b64")`) occasionally fails under load — likely a random hex id containing "b64"; make the assertion field-specific.
- 2026-12-15 S4c done → S4 closed: harness-agent ACP name canonicalization (`canonical_acp_tool_name`, `acp/types.rs`), `HarnessConfig::canonical_allowed_tools` and MCP schemas resolve descriptor-backed tools via harness-core (`Acp`/`LocalMcp` surfaces); worker + worker-lite advertised tools from `workspace_tool_names(FleetWorker)` (+ non-workspace ACP tools only with `acp`); worker `policy_gate::worker_rule_for` / `exec::is_worker_{read,shell}_tool` take the rule from `WorkspaceToolDescriptor::worker_rule`; `-h agent` tool lists generated. Gate met: a new read-like tool needs only descriptor + executor (+ explicit `worker_rule`). Remaining hand lists (S6/S8): legacy `ls/edit/search/shell` fallback arms in `policy_gate.rs`/`exec.rs`, `files/*` RPC capability names, `installed_backends`, agent-help role/backend flags, permission_class `read` mention. Risk to watch: a descriptor whose `Acp` and `LocalMcp` flags differ may be advertised via proxy but rejected by direct ACP callback (`mcp.rs:258` vs `callbacks.rs:1221`). Pre-existing: `cargo test -p worker --no-default-features` does not compile (tests.rs ~1266–1500 use acp-only fns); only `cargo check` is a gate.
- 2026-12-15 S5 done (A `bf8aec2` + B + C): design `docs/research/s5-main-agent-worker-adapter.md`. Main Agent gets `worker_<tool>` proxies generated from `remote_workspace_tools()` (only descriptors with FleetWorker + `project_remote` + `worker_rule`); direct proxy and nested `fleet(action=tool|exec)` share one admission (`main_agent/workspace.rs` → `fleet/server/worker_target.rs`); caller principal captured per prompt and kept through queues/session switches (no-provenance restored entries never start a turn); scoped worker protocol `harness/tool_{preflight,call}_v1` with confined project-root guard, non-consuming lease preflight and exactly-once consume; single-use bound dispatch records; `any_failed` propagated; worker output in redacted, `</data`-escaped `<data source="worker">` envelope (32 KiB). Acceptance: `tests/s5_workspace_proxy.rs` (real server + worker + Main MCP bridge, mock ACP). Behaviour changes: descriptor-backed `fleet/tool` (`read`) requires workers with `scoped_tool_call` (upgrade workers together with server); offline/unsupported targets fail before any approval prompt (Telegram bug005 tests now use `fleet prompt` as the gated action). Deferred: independently compiled `read_upper` fixture + server-filesystem spy for the §5 acceptance; `LeaseLedger` is in-memory (leases lost on restart, fail closed).
- 2026-12-15 S6 part 1 done: `ls`/`search`/`edit`/`shell` migrated to `workspace_tools!` descriptors (clap+serde+schemars args, `deny_unknown_fields`, ls/search → Traverse, edit → EditPath, shell → Shell, all `project_remote`); legacy schemas, `ToolSubcommand` arms, worker/server legacy fallbacks and `require_legacy_fields` removed. Main Agent now sees `worker_{ls,read,search,edit,shell}` (edit/shell operator-gated + `edit`/`exec` token action). Behaviour changes: unknown/empty args rejected before approval; `fleet/tool` + `fleet/exec` for workspace tools only via `harness/tool_call_v1` (old workers without `scoped_tool_call` rejected; `fleet/exec_stream` unchanged); `EditArgs` schema uses `$defs.TextEdit`. Remaining hand lists: `acp/permission_class.rs` (~186/221/318 read-only names), `fleet/tokens/types.rs` `READ_ONLY_TOOL_NAMES`, agent tools (`subagent`/`fleet`/extras → S6 part 2), `MAIN_TOOL_NAMES`/`ADMIN_TOOL_NAMES` (S7).
- 2026-12-15 S6 part 2 done → S6 closed: `AgentToolDescriptor` registry (`agent_tools!` in `crates/harness-agent/src/tools/descriptor.rs`) for subagent, fleet and the 11 opt-in extras (scope_request, design review/edit, skill_read, container_run, web_search/fetch, browser, telegram_reply, knowledge, inbox) with access class (`Subagent`/`Fleet`/`Extra{plan_allowed}`), offer condition and schema (9 schemars-backed, parity fixtures in `tools/schema_parity.json`); MCP schemas, ACP canonicalization, config defaults, `permission_class.rs` Plan/AutoRead/nested-fleet decisions and worker ACP advertisement derive from workspace + agent descriptors; `workspace_tools!` no longer appends agent names (core keeps legacy parser names in `toolset.rs`). No intended behaviour change. Remaining hand lists: `harness-core/src/tools/toolset.rs:20–23,162`, `acp/mod.rs:2030,2091,2117` (scope escalation/shell project policy), `subagent/exec.rs:563`, execution dispatch in `tools/mod.rs:132` + `acp/callbacks.rs:496,1652`, `fleet/tokens/types.rs:41`, server `MAIN_TOOL_NAMES`/`ADMIN_TOOL_NAMES` (S7).
- 2026-12-16 S7 sign-off: behaviour-preserving consolidation only (design doc §7). No tightenings, no default blocking of new ops (AutoAll keeps covering them), FullAuto = skip-all incl. provision broker auto-advance; restart → `Ask` and human-only enabling unchanged. No `bug/` entries for §3 findings.
- 2026-12-16 S7 slice A done: `crates/server/src/ops/` (`catalog.rs` one descriptor per server op with profile membership, schema factory, read-only + approval classification, `auto_safe` fn and `AutoModePolicy` default `Covered`; `registry.rs` collision validation, `worker_` prefix reserved; `policy.rs`; frozen parity `tests.rs`). `MAIN_TOOL_NAMES`/`ADMIN_TOOL_NAMES`, schemas, ACP admission, read-only check, `required_approval` and `MainApprovalMode::allows` (AutoSafe table + AutoAll denylist) now derive from it. Behaviour unchanged (parity tests). Next: slice B/C reduced per §7 (FullAuto provision broker auto-advance), then S7b slices 1, 3, 6.
- 2026-12-16 S7b slices 2, 4, 5 done: harness-agent strict-tools/remote notice now list `fleet` + attached extras, one shared `EXTERNAL_CLI_AGENT_POLICY` (advisor gained `codex exec`/`mini_harness -p`), manager/advisor/research directives filled from `SUBAGENT_ROLES`/tool consts; workflow-core `REPORT_INSTRUCTIONS` from report keys, `OrchestrationPromptParams` injected by server direct handoffs, `DesignPromptConfig` added (not yet exported/persisted: TODO small follow-up); `-h agent` lists roles/tools/toolsets from registries (gained `advisor`, `fleet`, 7 extras); skill index uses `SKILL_READ_TOOL`; Telegram audio sentinels shared. Needle tests → registry-parity + determinism tests. Workspace tests: 2159 passed, 0 failed.
- 2026-12-16 S7b slices 1, 3 + DesignPromptConfig follow-up done: `MAIN_DIRECTIVE` (now lists `inbox` and every `worker_*` proxy) and `ADMIN_SYSTEM_DIRECTIVE` (per-session `inbox`/`ask_human`/`telegram`) render from the `ops` registry; worker advisor prompt no longer puts `max_calls` in the cached prefix; `PROJECT_MANAGER_DIRECTIVE` composed from harness-agent's manager directive + `EXTERNAL_CLI_AGENT_POLICY`; autofix prompt renders `PROTECTED_PATH_PATTERNS`; `DesignPromptConfig` exported, optional in `DesignLoopInput`, persisted in state (legacy JSON loads), server + client pass `DesignTool::name()`. Note: fenced-block fallback parsers still accept only default labels and vote validation keeps 60% regardless of `min_coverage_pct`. Workspace tests: 2169 passed, 0 failed. Remaining S7b: slice 6 (after S7 B/C), slice 7 (after S8).
- 2026-12-16 S7 FullAuto provision done (per §7 sign-off): Main `provision.request` under live FullAuto with an Admin-level enabler approves exactly the newly created broker request via `decide(..., params_hash, enabler actor, "full-auto")`; Ask/AutoSafe/AutoAll and earlier pending requests unchanged; claim/one-time token/worker binding stay human. Docs synced to 62a333d (server admin/main_agent/ops, workflow-core, subagent, worker fleet). With slice A this closes S7 as reduced by §7; remaining S7b slice 6 (telegram schema approval text + action enums from registry) and slice 7 (after S8).
- 2026-12-16 S7b slice 6 done: Main/Admin MCP schema action enums/descriptions from shared `*_ACTIONS` consts and domain consts (OnceLock-cached), `fleet` proxy examples from `remote_workspace_tools()`, profile-accurate `telegram` schema (Main `notify` autonomous, `list` alias listed).
- 2026-12-16 S8 done (design `docs/research/s8-backend-catalog.md`): `register_backends!` table in `harness-agent/src/backends/catalog.rs` (+ `selection.rs`, `preferences.rs`) with `all/picker/primary/auto_backends`, `cli_ids`, `find_backend`, `preset_id`, `role_id`, `account_family`; `Custom` distinct; role normalization separate. CLI/help, serve CLI, subagent schemas/dry-run, reasoning levels, external-CLI examples, role defaults/candidates, settings validation/session caps, worker probe, Admin API payloads, REPL + Neovim (`settings/get`, `catalog/update`, minimal `auto` Lua fallback) and Telegram `/role`, `/accounts` consume it; per-surface orders preserved. Host fix: restored the Neovim picker's deliberate OpenCode `deepseek/deepseek-flash` extra (S8 had dropped it) and taught the catalog parity test about it. Left on purpose: SQLite `parse_account_backend`, AGY quota-bucket hints, unconnected-tab reasoning fallback, DeepSeek usage lookup. Codex quota ran out mid-run; finished by an agy neon manager. Tests: workspace 2198 + fix, nvim headless 98/98. Remaining S7b: slice 7 (now unblocked by S8).
- 2026-12-14 S2 draft: `docs/research/repo-backbone-design.md` (Astra) — awaiting user answers to its open questions.

## 4. Acceptance (whole redesign)

- Add a workspace tool: **≤ 2** edit sites (descriptor + executor). It is visible on CLI, local MCP, ACP, `-h agent`, docs, worker (if worker-safe) **and** the Main Agent through the authorized worker adapter — and nowhere it is not opted in or not allowed.
- Add a server operation: one `ServerOpDescriptor` (schema + prevalidate + execute + mandatory approval policy) → Main Agent and Admin MCP; it cannot compile without an approval policy.
- Add a backend: provider impl + **1** catalog entry (+ `AccountFamily` impl if it has accounts); no UI list edits (Neovim/Telegram read the catalog).
- Add a public API field: **1** Rust DTO change in `harness-wire`; server and Rust client use the same type.
- A CLI subcommand and its Main Agent counterpart (e.g. `account`) are the same operation object, registered twice with different policies.
- Inventory tests turn drift into a test failure; `main_tool_schemas()` / `admin_tool_schemas()` contain zero workspace-local tools; worker-lite advertised tools ⊆ `CORE_WORKSPACE_TOOLS`.
- No security invariant from `AGENTS.md` §3 is weakened; approval, lease, RBAC and account-isolation tests unchanged or extended.

## 5. Design consultation (2026-12-14)

Reviewers: **Astra** (`codex/gpt-6.3-astra`, high) and **Neon** (`agy/gemini-4-neon`, high), read-only, both checked claims against code. Verdict from both: **approve the direction, revise before freezing.**

### Agreed revisions (both reviewers)

1. **Discovery currently affects authorization (P0).** `main_agent/mod.rs:115–121` implements `AutoAll` as a denylist + `MAIN_TOOL_NAMES.contains()`, and `main_agent/tools.rs:395–405` returns `None` approval for unmatched `(name, action)`. An auto-registering table would silently auto-approve a new privileged op. → every server op carries a **mandatory, fail-closed `ApprovalPolicy`**; missing classification denies.
2. **Split descriptors by execution plane (P0).** Workspace tools (local `WorkspaceGuard` or fleet worker), agent tools, and server control-plane ops are different things; `admin/tools.rs:591–607` already asserts workspace tools are never exposed on the server host. A single `surfaces` bitset lets a one-bit mistake expose `shell` on the server. → `WorkspaceToolDescriptor` (surfaces: CLI, LocalMcp, Acp, FleetWorker — **cannot express MainAgent**), `AgentToolDescriptor`, `ServerOpDescriptor` (surfaces: MainAgent, AdminMcp, CliCtl), sharing a small `ToolMeta`.
3. **The "CLI tool → Main Agent" pipe must be reframed.** The root CLI depends on `server`, not the reverse, so `server` cannot discover descriptors declared in `src/main.rs`. The user's goal is reached instead by S5: workspace tools reach the Main Agent through an explicit `ExecutionTarget::Worker` adapter (validated target, leases, approvals), never on the server filesystem.
4. **Same name ≠ same contract.** `knowledge` is task-bound/project-scoped in `harness-agent` but has an explicit project selector in the Main Agent. → namespaced internal IDs + surface-specific public names/argument projections; never merge by display name.
5. **A single access enum is not a policy.** `worker/.../policy_gate.rs:278–331` enforces different things per tool (read lease vs write lease vs recursive traversal vs shell lease + deadline clamp). Access class is for docs/routing only; executable checks stay with the enforcing component. ACP's three permission paths (`callbacks.rs:893, 1299, 2236`) share classification but keep Plan mode / child-session rules.
6. **Wire DTOs get their own tiny crate** (`crates/harness-wire`; Astra called it `admin-wire`): putting `TokenView` in `harness-core` would drag `Role`, `AdminLevel`, `TokenStatus`, `TokenScope` into worker-lite. Keep persistence types, auth methods and secret-bearing one-shot responses server-local.
7. **Codegen:** *(`ts-rs` TypeScript generation dropped with the Web UI removal.)* `schemars` for tool `*Args` → MCP/ACP JSON Schema and future code-mode `help()`. `typeshare` rejected.
8. **Backend metadata must not be duplicated again:** `BackendProvider` (`backends/mod.rs:19–38`) already owns ids/aliases/models/levels; the catalog owns only eligibility, family link, ordering.
9. **Missing pieces added:** settings schema step (S9); `HARNESS_TOOL_NAMES` mixes `subagent`/`fleet` with the 5 workspace tools (`worker/managed.rs:249` strips them by `cfg!`) → separate canonical vocabulary from compiled availability; `container`/`web`/`browser` extras are agent tools; Neovim `settings_model.lua:26–49` and `picker/preview.lua:83–88` hard-code backends/settings (and the fallback omits `xhigh`) → Lua reads live schema from the bridge; Telegram keeps `define_commands!`.
10. **External types:** reject the blanket "wrap every third-party type" rule. Wrap only where the wrapper enforces an invariant, stabilizes a cross-crate public contract or enables substitution (TLS builders/glob re-export, escalation receivers, named wire DTOs). Keep `serde_json::Value` for open-ended data. Keep the 11 existing domain traits with their owners; new core contracts are the shared fs/RPC primitives.
11. **Inventory tests must be independent** (expected behaviour vs actual discovery + invocation), covering direct hidden calls, alias collisions, expired leases, revoked grants, unsupported builds and all approval modes.

### Open choice for S2 (reviewers differ)

- **Clap strategy.** *Neon:* put `#[derive(clap::Args, serde::Deserialize, schemars::JsonSchema)]` on the same `ReadArgs`/`LsArgs`/… structs in `harness-core` (already depends on `clap`) and `#[command(flatten)]` them in `src/main.rs` — one struct drives CLI parsing, JSON decoding and MCP `inputSchema`. *Astra:* keep clap derive for the top level but build the workspace-tool subtree dynamically from descriptors (clap builder API), with explicit argument adapters where CLI semantics differ today (`read` omits `max_line_chars`, `edit` sets `create_if_missing`, `shell` joins args and converts seconds → ms; `src/main.rs:1965–2008`). Both agree that merely *validating* the existing `ToolSubcommand` enum keeps an extra edit site and fails the acceptance target. Recommendation to evaluate in S4: Neon's shared-`Args` approach, with per-field `#[arg]`/`#[serde]` attributes covering the CLI differences, falling back to Astra's adapters where a field cannot be shared.
- **Crate name:** `harness-wire` (Neon) vs `admin-wire` (Astra). `harness-wire` preferred because events and fleet public views will live there too.

### API sketches (from the reviews, to refine in S2)

```rust
// harness-core: shared metadata
pub struct ToolMeta { pub id: &'static str, pub aliases: &'static [&'static str],
                      pub summary: &'static str, pub input_schema: fn() -> serde_json::Value }

bitflags! { pub struct WorkspaceSurfaces: u8 { const CLI=1; const LOCAL_MCP=2; const ACP=4; const FLEET_WORKER=8; } }
pub struct WorkspaceToolDescriptor { pub meta: ToolMeta, pub group: ToolGroup, pub access: AccessClass,
    pub surfaces: WorkspaceSurfaces, pub clap_command: fn() -> clap::Command,
    pub execute: fn(&WorkspaceGuard, serde_json::Value) -> BoxFuture<'_, ToolResult> }

// server: control-plane ops
bitflags! { pub struct ServerSurfaces: u8 { const MAIN_AGENT=1; const ADMIN_MCP=2; const CLI_CTL=4; } }
pub enum ApprovalPolicy { AutoSafe, AutoAll, PrivilegedAdminOnly, ByAction(fn(&Value) -> ApprovalDecision) } // no Default
pub struct ServerOpDescriptor { pub meta: ToolMeta, pub surfaces: ServerSurfaces, pub approval: ApprovalPolicy,
    pub prepare: fn(&MainOpCtx, &Value) -> Result<PreparedOperation>, /* execute rechecks authority */ }
pub struct PreparedOperation { pub target: ExecutionTarget, pub approval: ApprovalRequirement, pub invocation: ValidatedInvocation }
pub enum ExecutionTarget { Server(ServerOperation), Worker(AuthorizedWorkerTarget) }
pub enum ApprovalRequirement { Autonomous, Human(AdminLevel), BrokerManaged }

// harness-agent: backend catalog (provider stays authoritative for its own metadata)
pub struct BackendDescriptor { pub provider: &'static dyn BackendProvider, pub family: Option<AccountBackend>,
    pub purposes: &'static [BackendPurpose], pub picker_order: Option<u16> }
pub enum BackendPurpose { Direct, Role, Picker, WorkerProbe, Settings }
```

### First three patches (both reviewers agree)

1. S1 — `SubagentAction` enum + drift fixes + independent inventory tests.
2. S3 — `crates/harness-wire` + `TokenView` shared by server and Rust client (restores the dropped token fields).
3. S4 — vertical `read` pilot as the architectural gate (then S5 brings it to the Main Agent through the worker adapter).

Full reviews: kept in the session scratchpad only; their substance is recorded above.
