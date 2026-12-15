<!-- S5 design by Astra (gpt-6.3-astra), 2026-12-15, read-only review. Source of truth for S5 slices A/B/C. -->

# S5 implementation plan — Main Agent workspace adapter

**Recommendation:** reuse `WorkspaceSurface::FleetWorker` together with `WorkspaceToolDescriptor::project_remote`. S4 already provides both flags. Adding `WorkspaceSurface::MainAgent` would contradict the approved execution-plane separation in `docs/research/repo-backbone-design.md:194–244` and `todo/açık/repo-omurga-redesign.md:144–145`.

The server should register guarded remote proxies with `ExecutionPlane::Server`. Workspace execution remains exclusively on the worker.

## 1. Current state

Paths below are relative to `crates/`.

| Responsibility | Current implementation |
|---|---|
| Workspace metadata | `harness-core/src/tools/workspace.rs:16–46,234–257,289–301` — surfaces, `WorkerRule`, descriptor factory. `read` already has `FleetWorker`, `ReadPath`, `project_remote: true`. |
| Workspace discovery and execution | `harness-core/src/tools/workspace.rs:312–397`, `tools/mod.rs:1279–1325` — descriptor lookup, surface filtering, guarded dispatch, legacy fallbacks. |
| Guard contracts | `harness-core/src/tools/contract.rs:49–75,107–185,211–282` — `CallCtx::without_workspace()`, `Tool`, `ApprovalPolicy`, `Gate`, `Guarded`, plane-specific `Registry`. |
| Main tool inventory | `server/src/main_agent/tools.rs:94–113,130–316` — static `MAIN_TOOL_NAMES` and `main_tool_schemas()`, including inherited `fleet` and `inbox` schemas. |
| MCP and ACP recognition | `server/src/admin/tools.rs:265–281,367–444,517–527`, `admin/agent/bridge.rs:109–128,226–250` — canonical names, MCP profile selection, ACP permission filtering and bridge dispatch. |
| Main dispatch | `server/src/admin/agent/tools.rs:15–102,264–285` — name admission, validation, approval classification and dispatch. `fleet` bypasses `MainAgentHub::call_tool` (`main_agent/tools.rs:523–540`). |
| Approval | `server/src/admin/tools.rs:463–484` — hardcoded read classification. `admin/agent/tools.rs:103–269` — automatic decisions, pending approvals, timeout and epoch checks. `admin/agent/guards.rs:21–104` — G11. `main_agent/mod.rs:92–122,847–856` — mode policy and pending resolution. |
| Internal fleet route | `server/src/admin/agent/tools.rs:426–502` — `get_or_mint_internal_ctl_token()` → `exec_fleet()` → `call_fleet_tool()`. `harness-agent/src/fleet/ctl/fanout.rs:425–477,504–519` sends `fleet/tool`. |
| Controller authorization | `server/src/fleet/server/ctl.rs:345–395`, `ctl_ops.rs:8–69,520–594` — `scope_check_action`, `scope_check_workers`, selector resolution. `fleet/tokens/types.rs:40–52` hardcodes tool-to-action mapping. |
| Worker dispatch | `server/src/fleet/server/ctl_ops.rs:624–697` — inflight limit, server-generated `exec_id`, approval grace, `harness/tool_call`. |
| Worker enforcement | `worker/src/fleet/worker.rs:585,673`, `worker/policy_gate.rs:21–33,172–205,246–352,378–420`, `worker/exec.rs:31–204`, `worker/files.rs:4–12` — policy, path, lease, allowlist, permission and execution. |
| Worker approvals | `server/src/fleet/server/approvals.rs:19–37,455–481,543–709` — Main-origin execution tracking, connection binding and FullAuto resolution. |
| Output | `server/src/admin/agent/helpers.rs:215–224`, `admin/agent.rs:75`, `admin/agent/tools.rs:310–349` — 32 KiB UTF-8 cap, banner and redaction. No `<data>` envelope yet. |

### Four gaps that must close before advertisement

1. **Caller authority is lost.** The internal Main controller authenticates with `scope: None` (`fleet/tokens/store.rs:184–201`). `main/*` checks the incoming controller's `main` action, then constructs an `AdminPrincipal` without its scope (`fleet/server/ctl.rs:465–497,523–533`).
2. **The protocol cannot carry project confinement.** `harness-core/src/fleet/proto.rs:450–458` has only name, arguments and execution ID. `WorkerCaps.subdir` applies to `RunTaskParams` (`:302–304,503–505`).
3. **Lease authorization occurs too early.** `policy_gate` consumes a lease before the worker's tool allowlist and any interactive approval. `LeaseStore::authorize` consumes a use and permits capability-based selection when the reference is absent (`harness-core/src/lease.rs:218–246`).
4. **Nested fleet calls remain independently callable.** Current validation checks nonempty selector and tool name (`admin/agent/helpers.rs:66–85`), without descriptor admission. The fanout result's `any_failed` flag is discarded at `admin/agent/tools.rs:498`.

## 2. Proposed design

### 2.1 Descriptor projection

Add an executor-free projection in `harness-core/src/tools/workspace.rs`.

```rust
pub struct RemoteSpec {
    pub meta: &'static ToolMeta,
    pub proxy_meta: &'static ToolMeta,
    pub rule: WorkerRule,
    pub validate: fn(Value) -> Result<Value, Denied>,
}

pub fn remote_workspace_tools()
    -> impl Iterator<Item = &'static RemoteSpec>;

pub fn remote_workspace_tool(name: &str)
    -> Option<&'static RemoteSpec>;
```

Generate static proxy metadata inside `workspace_tools!` using `concat!("worker_", $name)` and a namespaced ID. This accommodates S4's `&'static str` metadata without leaking dynamically allocated strings.

Eligibility requires **all** of the following.

- `supports(WorkspaceSurface::FleetWorker)`
- `project_remote == true`
- A present, valid `worker_rule` consistent with `meta.access`

Reject inconsistent descriptors and normalized name/alias collisions during registry construction. Reserve `worker_` against existing Main operations. Expose only canonical prefixed names. Resolve nested registered aliases to their canonical inner names before authorization.

Do not derive proxies from `workspace_tool_names(FleetWorker)` alone. That iterator includes legacy tools.

### 2.2 Server adapter

New `server/src/main_agent/workspace.rs` and `server/src/fleet/server/worker_target.rs`.

```rust
enum ExecutionTarget {
    Worker(AuthorizedWorkerTarget),
}

struct AuthorizedWorkerTarget {
    worker_id: String,
    conn_id: u64,
    project: Option<ProjectBinding>,
    action: ScopeAction,
    lease: Option<LeaseRef>,
}

struct PreparedWorkerCall {
    spec: &'static RemoteSpec,
    targets: Vec<AuthorizedWorkerTarget>,
    arguments: Value,
    authority: InvocationAuthority,
}

fn worker_proxy_schemas() -> Vec<Value>;

async fn prepare_worker(
    authority: &InvocationAuthority,
    input: RemoteInput,
) -> Result<PreparedWorkerCall, Denied>;

async fn dispatch_worker(
    call: PreparedWorkerCall,
) -> Result<String, Denied>;
```

Keep target constructors private to the resolver. The proxy implements `Tool<PreparedWorkerCall>` with `ExecutionPlane::Server`, wrapped by `Guarded<PreparedWorkerCall, WorkerRequirement>` using `CallCtx::without_workspace()`.

S4's `CallCtx` contains only workspace context. Supply trusted invocation state through the server gate instance. Keep principal, grants, session epoch, turn generation, bridge identity and cancellation outside model arguments.

**Main discovery changes**

- Replace static-only name checks with a combined `main_tool_names()` / `is_main_tool()` derived from existing operations and remote specs.
- Extend `main_tool_schemas()`, ACP canonicalization, mode recognition and the Main directive.
- Keep ordinary Admin MCP schemas unchanged.
- Route proxies before the orchestration fallback in `handle_admin_tool_call`. They must never inherit `required_approval()`'s default `None` (`main_agent/tools.rs:393–403`).
- Preserve the existing MCP schema-based call filter (`harness-agent/src/mcp.rs:365–393`). The static MCP schema snapshot describes eligible proxies. Live target availability and authority are checked on every invocation.

### 2.3 Target resolution and shared admission

Example public call:

```json
{
  "name": "worker_read",
  "arguments": {
    "project_id": "api",
    "arguments": { "path": "src/lib.rs", "limit": 80 }
  }
}
```

Require exactly one `project_id` or `worker_id`, with `additionalProperties: false`. The nested `arguments` schema comes directly from the descriptor.

1. **Decode and normalize.** Both `worker_read` and Main `fleet(action="tool")` enter the same `prepare_worker`. Reject unknown names, hidden descriptors, recursive fleet, unauthorized agent tools, malformed arguments and injected authority fields.
2. **Resolve trusted targets.** Use `Projects::get` semantics (`projects.rs:145–164,195–205,330–334`), require active status, valid relative subdir and live project permission. Bind a digest of the relevant project configuration since `Project` currently has no revision field. Bare workers require explicit worker-wide authority and `validate_worker_id`, never selector syntax.
3. **Check caller grants.** Preserve incoming controller scope across `main/prompt`, queues and bridge dispatch. Recheck token activity, effective level, group bindings and server-owned admin tags using `admin/rbac.rs:16–37` and `admin/rmm_api.rs:27–51`. Project-bound authority cannot select a worker root.
4. **Pin workers.** Resolve current handles using `FleetState::matching_workers` (`fleet/server.rs:890–909`), verify `conn_id`, live `caps().tools`, capability support and draining state. Direct proxies require one worker. Legacy authorized selector fanout pins every member and rejects a mixed or subsequently expanded set.
5. **Bind dispatch.** Create a private, expiring, single-use server record containing the canonical argument digest, caller grants, targets, project bindings and approval receipt. Add a bound variant of `call_fleet_tool` carrying only an opaque dispatch ID alongside the existing controller request. The authenticated internal Main route must consume and verify that record. Reject missing, replayed or mismatched records.
6. **Recheck immediately before sending.** Preserve server-issued execution IDs, inflight limits and approval grace. Never rerun an unpinned selector against a changed fleet.

Fix principal capture after session switching (`admin/agent/session.rs:389–416,483–495`) and split queued batches by authority (`main_agent/mod.rs:1564–1628`). Missing provenance must fail closed.

### 2.4 Scope actions and compatibility

| Worker rule | Required token action | Main approval |
|---|---|---|
| `ReadPath`, `Traverse` | `tool` | Autonomous |
| `EditPath` | `edit` | Operator |
| `Shell` | `exec` | Operator |
| Missing or inconsistent | Deny | No prompt |

Replace the descriptor-backed branch of `action_for_tool` and `is_admin_tool_read_only` with shared rule classification. Keep tool-name allowlisting independently enforced.

Until S6, preserve explicit legacy handling for `ls`, `search`, `edit`, `shell` through their existing authorized fleet routes. A descriptor lookup always takes precedence over fallback. A migrated descriptor that opts out must never fall through to legacy handling.

Apply equivalent shell eligibility to Main `fleet(action="exec")`. Keep separately authorized `subagent` handling distinct. Unknown tools must fail even with unrestricted controller scope.

### 2.5 Worker protocol and leases

Add `WorkerCaps.scoped_tool_call: bool` with `#[serde(default)]`, plus distinct methods:

- `harness/tool_preflight_v1`
- `harness/tool_call_v1`

Use a strict frame containing canonical name, arguments, server-generated execution ID, trusted relative project root and optional existing `harness_core::lease::LeaseRef`.

A separate method prevents old workers from silently ignoring confinement fields. Permit the original `harness/tool_call` only for explicitly authorized, unconstrained worker-wide calls.

On the worker:

- Make `scope::resolve_subdir` available without ACP (`worker/scope.rs:161–186`).
- Construct a confined child `WorkspaceGuard` with outside access disabled, retaining parent secret restrictions and applicable local policy. Use the same guard for validation and execution.
- Perform descriptor, allowlist, path, permission and lease preflight without consuming a use. Repeat live checks after approval and consume exactly once immediately before execution.
- Preserve existing rule-specific path checks, signed lease validation, revocation, expiry, use limits and shell deadline clamping.
- Require an exact trusted lease reference when the policy requires one. Resolve it from server-recorded authorized grants. Never borrow another task's lease or mint one automatically. Existing grants are Admin-owned (`admin/api/routes_workers.rs:38–60`, `fleet/leases.rs:85–137`).
- Execute through `execute_workspace_tool(FleetWorker, &guard, ...)` on both full and lite builds. Do not route scoped calls through the current full worker's root-bound `direct_handler`.

If the worker is offline, draining, unsupported or unauthorized, return a sanitized `isError: true` before prompting. Busy, timeout and remote failures propagate as failures, including `any_failed`. No local fallback or automatic retargeting.

### 2.6 Approval and output

| Mode | Admitted reads | Operator writes/exec |
|---|---|---|
| Ask | Run | Human approval |
| AutoSafe | Run | Human approval |
| AutoAll | Run | Auto if G11 permits |
| FullAuto | Run | Auto if G11 permits, including eligible worker approvals |

Worker policy and leases remain independently mandatory in every mode. Bind decisions to the original principal, operation, argument digest, target set, epoch and turn. An insufficient approver cannot approve or reject. Only explicitly internal FullAuto turns may use the enabling Admin's authority.

Preserve S2 defaults for the latest sanitized account snapshot, authorized legacy fanout and FullAuto handling of **newly submitted eligible broker requests only**. Existing Ask-era provisioning requests remain pending.

At model ingress, extend `format_untrusted_worker_report()` to redact, escape mixed-case `</data` using `knowledge::sanitize::escape_data_close` (`knowledge/sanitize.rs:317–336`), apply the UTF-8-safe cap and emit a complete envelope.

```text
[untrusted worker output]
<data source="worker">
...
</data>
```

Cover successful output and worker-originated errors. Sanitize audit details, approval summaries and persisted task history separately before truncation or storage (`fleet/server/ctl.rs:312–333`, `ctl_ops.rs:613–622,797–805`). Preserve programmatic controller framing.

## 3. AGENTS.md §3 security review

| Invariant | Preservation |
|---|---|
| Secret hygiene | Redact success, error, event, audit and history boundaries. Keep dispatch records private, token-store visibility and constant-time comparisons unchanged. |
| Secret-file policy | Enforce parent and child deny rules, protected paths, search exclusions, additive project policy, human-owned exceptions and sandbox masks. |
| Human-only accounts | No credential handles, profile mutations, login or provider execution. Keep unconditional account-root denial and existing isolation modes. |
| Provision, modes and G11 | Preserve human-only FullAuto enablement, restart downgrade, AutoAll exclusions, token-list-only Main access and required approver levels. |
| Device pairing | No changes to TLS, Ed25519 proofs, pairing-code secrecy or fingerprint binding. |
| Prompt injection | Complete escaped `<data>` blocks for worker material. Preserve checkpoint system-role validation and existing media/handoff boundaries. |
| Skill integrity | Preserve location-derived trust, no-follow and link checks, hashes, repository-skill rejection and protected mounts. |
| Telegram isolation | No `admin_events_tx` subscription, Notify approval buttons, model-selected chat IDs or inherited reply sinks. Preserve silent unauthorized denial and opaque single-project `OriginRef`. |

**New attack surfaces requiring negative tests:** nested surface bypass, alias confusion, confused-deputy use of the internal token, dispatch-record replay, principal mixing, selector expansion, worker reconnection during approval, project-root replacement, symlink escape, protocol downgrade, cross-task lease consumption, double spending and malicious worker output.

## 4. Disjoint implementation slices

Paths below are relative to the repository root. Brace notation expands to individual files.

### Slice A — Core contract and worker enforcement

- `crates/harness-core/src/tools/{workspace.rs,workspace/tests.rs,mod.rs,secrets.rs}`
- `crates/harness-core/src/{fleet/proto.rs,lease.rs}`
- `crates/worker/src/fleet/worker.rs`
- `crates/worker/src/fleet/worker/{connection,scope,policy_gate,exec,tests}.rs`
- `crates/{harness-core,worker}/API.md`

**Tests:** remote eligibility matrix, static metadata collisions, old capability decoding, confined project execution, parent secret-policy inheritance, traversal and symlink rejection, non-consuming preflight, revoked/expired/exhausted leases, and exactly-one-use execution.

### Slice B — Fleet authorization and bound transport

- `crates/harness-agent/src/fleet/{ctl.rs,ctl/fanout.rs}`
- `crates/server/src/fleet/{server.rs,leases.rs,tokens.rs}`
- `crates/server/src/fleet/tokens/{types,store,tests}.rs`
- `crates/server/src/fleet/server/{ctl,ctl_ops,worker_target,approvals,tests}.rs`
- `crates/server/src/admin/bulk.rs` — exhaustive `WorkerCaps` test literal
- `crates/harness-agent/API.md`
- `crates/server/src/fleet/API.md`

**Tests:** action/tool/worker intersection, unrestricted-token surface rejection, missing or replayed dispatch IDs, authorized fanout, changed membership, reconnect, stale project binding, timeout cleanup, grant revocation and unchanged ordinary controller behavior.

### Slice C — Main adapter and approval integration

- `crates/server/src/main_agent/{mod,tools,workspace}.rs`
- `crates/server/src/admin/{tools,agent}.rs`
- `crates/server/src/admin/agent/{types,bridge,session,guards,helpers,tools,audit_tests}.rs`
- `crates/harness-agent/src/mcp.rs` — proxy inventory and invocation tests
- `crates/server/API.md`
- `tests/s5_workspace_proxy.rs` — new acceptance harness

**Tests:** schema and ACP recognition parity, direct/nested equivalence, ordinary Admin exclusion, all four approval modes, G11, stale session and mixed-principal refusal, zero prompts on invalid inputs, escaped output and secret sentinels.

**Order:** freeze A/B interfaces first. Develop A and B in parallel, with C preparing its registry and tests against those signatures. Integrate A → B → C. Enable Main advertisement only after shared nested admission and constrained worker dispatch pass.

## 5. Architectural acceptance test

Extend S4's `read_upper` fixture (`harness-core/src/tools/workspace/tests.rs:24–38,185–221`) with an independently compiled positive variant. Keep the existing local-only fixture as the negative control.

1. Build a temporary fixture workspace containing the completed S5 implementation.
2. Add only a core descriptor and executor for `read_upper`, with `FleetWorker`, `ReadPath` and `project_remote: true`. Keep server and worker sources byte-identical.
3. Start an authenticated Main bridge and a real worker with separate roots. Put different sentinel content at the same relative path on each host.
4. Assert Main MCP `tools/list` contains exactly one `worker_read_upper`, with the expected independently asserted argument schema. Ordinary Admin must omit it.
5. Invoke the direct proxy and nested fleet route. Both must return the uppercase **worker** sentinel, wrapped and redacted. Assert authenticated worker receipt and zero server workspace accesses using a filesystem spy.
6. Repeat with each opt-in removed, missing rule, unauthorized scope, disconnected worker and unsupported scoped protocol. Assert no execution, unauthorized approval prompts or host access.

**Pass criterion:** adding the descriptor and executor is sufficient for discovery and actual authorized execution. No server registration, approval mapping, schema, worker dispatch or token-action edit is permitted for the fixture.

After implementation, run the repository's standard formatting, workspace checks, standalone worker build checks, affected tests, workspace tests and documentation check.

This was a read-only design review. No files were modified and no Cargo or Git commands were run. The proposed protocol, authorization records and acceptance harness remain implementation work.
