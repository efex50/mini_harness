# Repository backbone · S2 design freeze proposal

**2026-12-14 · redesign · Proposed for user approval**

[Decision record §2.5](../../todo/açık/repo-omurga-redesign.md) takes precedence over the earlier review. [Repository audit](../archive/research/repo-backbone-audit-2026-12-14.md) supplies the baseline. [AGENTS.md §3](../../AGENTS.md) supplies the invariants. This is a design document. All Rust below describes proposed interfaces. Line numbers refer to the inspected source tree.

**Freeze dynamic execution and explicit admission.** One operation owns its arguments, behavior and result. A surface projects its schema, supplies a policy and registers the decorated object. Adding a descriptor propagates discovery only to eligible surfaces. Calling by name, alias or nested RPC always goes through the same admission path. A new read-like tool should cost two production edits, down from nine locally and twelve with fleet.

## 1. One operation, guarded at each entry point

### Object-safe contract in harness-core

```rust
use std::{future::Future, pin::Pin, sync::Arc};
use serde_json::Value;

pub type BoxCall<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExecutionPlane { Workspace, Agent, Server }

pub struct ToolMeta {
    pub id: &'static str,                 // e.g. "workspace.read"
    pub name: &'static str,               // default public spelling
    pub aliases: &'static [&'static str],
    pub summary: &'static str,
    pub input_schema: fn() -> Value,
    pub output: OutputKind,
    pub access: AccessClass,              // documentation and routing
}

pub trait Tool<A = Value>: Send + Sync {
    fn meta(&self) -> &ToolMeta;
    fn plane(&self) -> ExecutionPlane;
    fn call<'a>(&'a self, ctx: &'a CallCtx, args: A) -> BoxCall<'a, ToolResult>;
}

pub trait ApprovalPolicy<A, R>: Send + Sync {
    fn classify(&self, ctx: &CallCtx, call: &A) -> Result<R, Denied>;
}

pub trait Gate<A, R>: Send + Sync {
    fn prepare<'a>(&'a self, ctx: &'a CallCtx, raw: Value)
        -> BoxCall<'a, Result<A, Denied>>;
    fn resolve<'a>(&'a self, ctx: &'a CallCtx, call: &'a A, need: &'a R)
        -> BoxCall<'a, Result<Decision, Denied>>;
    fn recheck<'a>(&'a self, ctx: &'a CallCtx, call: &'a A,
                   need: &'a R, decision: &'a Decision)
        -> BoxCall<'a, Result<(), Denied>>;
}

pub struct Guarded<A, R> {
    inner: Arc<dyn Tool<A>>,
    policy: Arc<dyn ApprovalPolicy<A, R>>,
    gate: Arc<dyn Gate<A, R>>,
    view: ToolMeta,
}
```

Use an explicit boxed future. Fixing `A` on the trait makes each specialization dyn-compatible. The lifetime borrows the tool and context across awaits, `Send` supports spawned handlers, and core needs no async macro or runtime-specific handle. Budget one box per async boundary. Keep the existing `ToolResult { output: String, is_error: bool }` at dispatch and adapt to MCP `isError`. Known operation results are typed before rendering.

`A` is the prepared input, including any resolved target and narrowly scoped service handles. `R` is the enforcing domain's requirement type. These parameters let worker and server share the decorator without putting Admin RBAC in core. The outer object is always `Arc<dyn Tool>` (default `Value`). `CallCtx` is an immutable adapter-created envelope with surface, invocation ID, session and turn identity, cancellation and trusted caller provenance. It has no deserializer. Server gates obtain the admitted principal, live mode and services through server-owned state keyed to this invocation. Workspace executors receive a bound guard. Model arguments cannot supply any of those handles.

```rust
impl<A: Send + Sync + 'static, R: Send + Sync + 'static> Guarded<A, R> {
    async fn invoke(&self, ctx: &CallCtx, raw: Value) -> Result<ToolResult, Denied> {
        let call = self.gate.prepare(ctx, raw).await?;
        let need = self.policy.classify(ctx, &call)?;
        let decision = self.gate.resolve(ctx, &call, &need).await?;
        self.gate.recheck(ctx, &call, &need, &decision).await?;
        Ok(self.inner.call(ctx, call).await)
    }
}

impl<A: Send + Sync + 'static, R: Send + Sync + 'static> Tool for Guarded<A, R> {
    fn meta(&self) -> &ToolMeta { &self.view }
    fn plane(&self) -> ExecutionPlane { self.inner.plane() }
    fn call<'a>(&'a self, ctx: &'a CallCtx, raw: Value) -> BoxCall<'a, ToolResult> {
        Box::pin(async move {
            self.invoke(ctx, raw).await.unwrap_or_else(|e| deny_and_audit(ctx, e))
        })
    }
}
```

`deny_and_audit` redacts errors before they reach logs or callers. The constructor requires all four fields. A decision is a one-use receipt bound to this invocation. Denials return `Err` and never produce a receipt.

`prepare` checks current offers, decodes once, validates action-specific invariants, resolves targets and checks caller access without side effects. Classification is synchronous and exhaustive. Unknown actions, conflicting fields, disabled capabilities, absent authority and invalid targets return `Err` **before** a prompt, broker request, lease use or executor call. Only a documented omitted action may select a default. Preserve explicit legacy normalizations per operation, including admin fleet's list shorthand. Never turn malformed types into list. Bind the approved canonical input to the exact value moved into the executor.

### Registry and construction proof

Use plane-specific descriptors for assembly, with dynamic objects for execution. Static rows or a declarative macro can enumerate factories. A function-pointer table with independent authorization and dispatch switches would retain the drift seen in `main_agent/mod.rs:94–121` and `main_agent/tools.rs:395–405`.

```rust
// server::ops::registry. Constructors and fields stay private to this module.
pub(crate) struct GuardedTool<S>(Arc<dyn Tool>, std::marker::PhantomData<S>);
pub(crate) struct Registry<S> {
    tools: std::collections::BTreeMap<String, Arc<dyn Tool>>,
    surface: std::marker::PhantomData<S>,
}
pub(crate) struct ServerOpDescriptor<S, A> {
    binding: ServerBinding<A>,
    policy: Arc<dyn ApprovalPolicy<A, ApprovalRequirement>>,
    surface: std::marker::PhantomData<S>,
}

impl<S: ServerSurface> Registry<S> {
    pub(crate) fn register(&mut self, entry: GuardedTool<S>) -> Result<(), RegistryError>;
    pub(crate) fn dispatch<'a>(&'a self, ctx: &'a CallCtx, name: &str, raw: Value)
        -> BoxCall<'a, ToolResult>;
}
impl<S: ServerSurface, A: Send + Sync + 'static> ServerOpDescriptor<S, A> {
    pub(crate) fn new(binding: ServerBinding<A>,
        policy: Arc<dyn ApprovalPolicy<A, ApprovalRequirement>>) -> Self;
    pub(crate) fn guard(self, services: &ServerServices)
        -> Result<GuardedTool<S>, RegistryError>;
}
```

Registry method signatures omit bodies. The generic core constructor is `Guarded::new(inner, policy, gate, view)`. Seal `ServerSurface` to markers such as `Main` and `AdminMcp`. Only `guard` constructs the proof, installing the concrete server gate and erasing the completed `Guarded` into the Arc. `ServerBinding` has a closed set of reviewed constructors for server operations and worker proxies.

No public raw-tool constructor, `From<Arc<dyn Tool>>`, mutable map, optional policy or `Default`. A CLI-guarded account object cannot be registered as Main. The type proves policy presence and correct assembly. Independent tests verify policy behavior. Keep raw dispatchers private and retire legacy fallback routes as each entry migrates.

Construct one registry per surface/profile. CLI, local MCP, ACP, worker, Main and Admin consume the corresponding factories. Telegram command handlers and Neovim bridge handlers resolve curated bindings through their own adapters, retaining command grammar, roles and session checks.

Index canonical IDs separately from surface names. Reject collisions across normalized names, aliases and reserved names at construction. Keep profile and server identity in lookup, including strict MCP prefix and metadata checks. Preserve distinct `agent.knowledge` (task-bound) and `server.knowledge` (project selector). Derive schemas, help, toolset groups and dispatch from the same entries. Filter offers by compiled support, positive opt-in, configured selection and live context, then repeat admission on direct calls. An empty selection stays empty.

## 2. Policy semantics and approval lifecycle

```rust
// server, using its existing AdminLevel contract
enum AutoThreshold { Safe, All, FullOnly, Never }
enum ApprovalRequirement {
    Autonomous,
    Prompt { required_level: AdminLevel, auto: AutoThreshold },
    BrokerManaged { required_level: AdminLevel, auto: AutoThreshold },
}
type MainPolicy<A> = Arc<dyn ApprovalPolicy<A, ApprovalRequirement>>;
struct AutoSafe(AdminLevel);
struct AutoAll(AdminLevel);
struct PrivilegedAdminOnly;
struct HumanOnly;
struct ByAction<A>(Box<dyn Fn(&CallCtx, &A)
    -> Result<ApprovalRequirement, Denied> + Send + Sync>);

impl<A> ApprovalPolicy<A, ApprovalRequirement> for PrivilegedAdminOnly {
    fn classify(&self, _: &CallCtx, _: &A) -> Result<ApprovalRequirement, Denied> {
        Ok(ApprovalRequirement::Prompt {
            required_level: AdminLevel::Admin,
            auto: AutoThreshold::FullOnly,
        })
    }
}
```

| Policy object | Classification after admission |
|---|---|
| `AutoSafe(level)` | Prompt with threshold Safe. Only explicitly reviewed actions qualify. |
| `AutoAll(level)` | Prompt with threshold All. Use for Operator fleet exec/prompt and writes, Admin project archive and Admin Telegram menu changes on Main. |
| `PrivilegedAdminOnly` | Admin prompt, FullOnly. Use for validated `update_request.request` with operator-configured repository and pinned update inputs. |
| `HumanOnly` | Require a trusted direct human capability for this action. Reject agent callers even with a human prompter, a pending approval or FullAuto. A verified human still passes operation-specific checks. |
| `ByAction<A>` | Match the validated enum exhaustively and delegate. Unknown and unsupported variants deny. No wildcard success. |
| `WorkerLease` | Worker-owned policy for the prepared worker call. Require local permission and the corresponding path, capability and lease checks. Its requirement type carries the gate plan. Main approval cannot discharge it. |

Only validated inputs reach fixed policies like `PrivilegedAdminOnly`. `ByAction` cannot dispatch to one until the action and target are known. The mode is input to the **server gate's resolver**. No executor reads it to decide authority. The following table applies only after admission and G11. “Ask” in a cell means queue an eligible human decision. Broker rows use the broker's own request.

| Requirement | Ask | AutoSafe | AutoAll | FullAuto |
|---|---|---|---|---|
| Explicit Autonomous | Run | Run | Run | Run |
| Prompt / Safe | Ask | Auto | Auto | Auto |
| Prompt / All | Ask | Ask | Auto | Auto |
| Prompt / FullOnly | Ask | Ask | Ask | Auto |
| BrokerManaged / FullOnly | Human broker | Human broker | Human broker | Bound broker auto-decision |
| Prompt / Never (ordinary Admin MCP) | Ask | Ask | Ask | Ask |
| Denied, including agent → HumanOnly | Reject | Reject | Reject | Reject |

**Preserve effective behavior.** Today the approval gate runs only for calls with a required level (`admin/agent/tools.rs:44–125`). Ask leaves explicit autonomous operations alone. The old AutoSafe allowlist includes already autonomous operations.

Keep admitted fleet reads, project list/show/create/pause/annotate/approvals_list, the current handoff and schedule actions, memory, knowledge, bug reports, diagnostics, skill reads, inbox, ask-human and Main Telegram reads/notify explicitly autonomous where they are today. Enumerate their supported variants in each operation. A question to a human still waits for an answer. Do not introduce prompts by mechanically converting the allowlist to Safe. Preserve distinct ordinary Admin MCP behavior, including human Operator approval for disconnect and non-read fleet calls, and Admin approval for Telegram mutations.

**Tokens.** Main exposes only `admin_tokens.list` in every mode. FullAuto can cover only admitted actions. Ordinary Admin MCP permits guarded freeze/unfreeze/revoke only with an Admin prompter, an Admin decision and an eligible non-admin token. Preserve CLI admin and admin-panel protection and the prohibition on agent create/rotate (`admin/agent/guards.rs:179–204`). No mode opens additional routes.

**G11 and lifetime.** Bind each pending decision to a unique request ID, canonical operation and arguments digest, surface, effective grants, target identity, prompter, required level, bridge identity, `session_epoch` and `turn_generation`. Preserve the pre-execution epoch check in `admin/agent/tools.rs:264–269` and the guarded resolver in `admin/agent/guards.rs:21–104`. Keep sensitive input private. Expose only a redacted summary. A human below the required level can neither approve nor deny. Leave the entry pending. Auto-resolution uses the original human prompter's live level, even in FullAuto. Only an explicitly internal turn under live FullAuto may use the enabling Admin in the absence of a human. Insufficient automatic level keeps an otherwise admissible request pending. Missing or revoked admission denies.

- Capture authority after a backend/account switch. Today `admin/agent/session.rs:388–424,482–497` can set and then clear the principal. Bind spawned bridge work at ingress. A missing principal, merged queue with different principals or lost queue metadata cannot become an internal turn. Split batches by authority or require re-admission.
- Resolve pending calls on mode changes with the same policy and binding. Apply the level check to immediate and queued decisions. On timeout, disconnect, cancellation, reset, stale bridge/turn, epoch change or failed recheck, refuse execution. Revalidate the source of an auto-decision against the live mode and enabler. Consume a decision once. Serialize the final check with dispatch or mutation at the owner, without holding registry locks across a human wait. Record decision source, actor, enabler and on-behalf-of from the decision itself.
- Only a human Admin enables FullAuto via private Telegram Admin DM step-up or bearer `PUT /api/main/mode` with exact `confirm: "full-auto"`. Keep the HTTP AutoAll confirmation too. Restart and dropped-session recovery reduce AutoAll and FullAuto to Ask and clear the enabler. AutoSafe survives restart. Bad/missing state defaults to Ask (`main_agent/mod.rs:650–662,819–874,916–948`).
- FullAuto also covers eligible pending and new Main/Middle Manager worker approvals, including scope. Verify server-recorded task ownership or exec ID plus worker and connection identity. Keep the separate scope application and success audit. Exclude ordinary Admin Agent, unrelated controllers and spoofed worker origins (`fleet/server/approvals.rs:455–481,543–709`).

**Provision is a separate state machine.** Today `main_agent/tools.rs:587–630` submits to `provision.rs:241–370`, which records `PendingHuman`. A successful tool call alone leaves the broker pending. S7 must wire the §3 FullAuto exception explicitly. Classify request as BrokerManaged(Admin, FullOnly), validate worker/reactivation kind, eligibility, tags, limits and normalized TTL, then create exactly one broker request. No second generic prompt. Bind the decision to request ID, origin, expiry and the broker's canonical SHA-256 of kind/name/TTL. Require the hash on this path.

Only an eligible live FullAuto decision may auto-approve that same request through the broker. Otherwise await human broker resolution. Check status and cancellation independently. Keep one-time Admin claim, remote enrollment approval and worker binding separate. Deny retired batches. Return sanitized status only. Never claim or deliver installation secrets to the model.

## 3. Execution planes and worker routing

| Plane | Owner and admissible bindings | Execution boundary |
|---|---|---|
| Workspace | Core `WorkspaceToolDescriptor` with CLI, LocalMcp, ACP and FleetWorker flags only | Local CLI/MCP/ACP or worker with an actual `WorkspaceGuard`. No Main or Admin bit. |
| Agent | `harness-agent` session bindings and `AgentToolDescriptor` | Agent runtime with explicit sinks, toolset, depth and project policy. No general server registration. |
| Server | `server` binds control operations and remote proxies for Main, Admin MCP or CLI control | Server services or authorized worker RPC only. A server binding has no workspace executor or local filesystem target. |

Plane describes the bound implementation. A shared control operation can run against local operator services on CLI and server-managed services on Main. The shared account and role operations report Server because they are control operations, even when their implementation lives in a lower library for reuse. A workspace proxy has plane Server and references the Workspace contract by ID. Its only effect is a worker request.

```rust
// core. RemoteSpec is safe to hand to a proxy, with no executor factory.
enum WorkerRule { ReadPath, EditPath, Traverse, Shell }
struct RemoteSpec {
    meta: &'static ToolMeta,
    rule: WorkerRule,
    validate: fn(Value) -> Result<Value, Denied>,
}
struct WorkspaceToolDescriptor {
    meta: &'static ToolMeta,
    surfaces: WorkspaceSurfaces,
    group: ToolGroup,
    worker_rule: Option<WorkerRule>, // required for FleetWorker
    project_remote: bool,            // opt into proxy generation
    bind_local: fn(Arc<WorkspaceGuard>) -> Arc<dyn Tool>, // already guarded
    validate: fn(Value) -> Result<Value, Denied>,
}

// server. Fields private to the target resolver.
enum ExecutionTarget { Server(ServerOperation), Worker(AuthorizedWorkerTarget) }
struct AuthorizedWorkerTarget {
    worker_id: WorkerId,
    conn_id: u64,
    project: Option<ProjectBinding>,  // id, revision, validated relative root
    tool: ToolId,
    action: ScopeAction,
    lease: Option<LeaseRef>,
}
struct WorkerCall { target: AuthorizedWorkerTarget, arguments: Value }
impl WorkerCall {
    fn into_dispatch(self) -> (ExecutionTarget, Value) {
        (ExecutionTarget::Worker(self.target), self.arguments)
    }
}
fn prepare_worker(ctx: &CallCtx, spec: &RemoteSpec, input: RemoteInput)
    -> Result<WorkerCall, Denied>;
```

The descriptor factory derives the remote contract from the same metadata and typed decoder as the local binding. Require FleetWorker opt-in as well as a remote contract. At dispatch, the server router matches `ExecutionTarget` exhaustively. Its Worker branch consumes a pinned worker call via the fleet client. Only control bindings can construct the Server variant. Use the same worker rule for local worker gating even when proxy exposure is off.

Generate Main names such as `worker_read` with an envelope such as `{"project_id":"p","arguments":{"path":"src/lib.rs"}}`. Permit exactly one project or exact worker ID where worker-wide access is authorized. Project-scoped callers cannot choose a bare worker. Reserve the proxy prefix. Keep local names out of both `main_tool_schemas()` and `admin_tool_schemas()` (`admin/tools.rs:535–556`). Ordinary Admin receives no new proxies implicitly.

1. **Resolve once.** The direct proxy and legacy `fleet(action="tool", selector, tool_name, tool_args)` converge before classification. Normalize the inner ID, require the same surface opt-in, decode its schema and reject raw hidden tools, recursive fleet, unauthorized agent tools and forged target/lease fields. Resolve a live allowed project to worker and relative subdir. Check project state, caller RBAC/group scope, worker availability, advertised tool and capabilities. For existing authorized fan-out, validate and pin the entire selected set before approval. Deny mixed or expanded sets. Never silently upgrade project scope to a worker root.
2. **Authorize and bind.** Derive token action from the rule. ReadPath and Traverse require `tool`, EditPath requires `edit`, Shell requires `exec`. A separately admitted subagent requires `subagent`. Unknown rules fail closed. Intersect caller restrictions with controller worker/action/tool scope. Preserve `scope_check_action` and `scope_check_workers` (`fleet/server/ctl_ops.rs:3–39,563–594`). The internal Main controller credential supplies transport identity only.

   Bind caller restrictions to a private single-use server dispatch record, consumed on the authenticated internal route. Reject absent or mismatched records for Main tool dispatch. Enforce the same shell eligibility on equivalent `fleet.exec` routes. Keep separate controller and Admin policies.
3. **Dispatch remotely.** Reuse `AdminAgent::exec_fleet` → `call_fleet_tool` → `fleet/tool` → `harness/tool_call` (`admin/agent/tools.rs:427–503`). Recheck connection ID, project revision, grants, mode and availability at send. Issue exec IDs server-side. No local fallback on missing worker, unsupported build, failure or timeout.
4. **Close the protocol gap in S5.** Currently `ToolCallParams` carries name, arguments and exec ID. `WorkerCaps.subdir` covers `RunTaskParams` only (`harness-core/src/fleet/proto.rs:302,450–458,503`). The relay in `ctl_ops.rs:670–697` forwards no project root or lease. Add a negotiated `scoped_tool_call` capability (default false) and a versioned worker method for constrained calls with a trusted relative project root and optional outer `LeaseRef { task_id, principal, lease_id }`. Reuse internal fleet routing. Reject unsupported peers before approval when constraints require it. A distinct worker method prevents old decoders silently ignoring scope. Only explicitly worker-wide, unconstrained calls can use the legacy frame.

   The worker resolves the project under its configured root, intersects parent restrictions and builds a confined guard for both gate and executor. String prefixing, shell cwd and a successful directory probe alone cannot enforce confinement.
5. **Enforce on the worker.** Reuse `policy_gate`, `check_tool_allowed`, `PermissionMode` and `WorkspaceGuard`. Where policy is configured, preflight without consuming a lease, then authorize exactly once against live policy after any wait. Preserve signed v2 validation, revocation, use limits, expiry and audit. If a worker-only check must precede a server prompt, use a non-consuming negotiated preflight, then recheck on execution. Missing required support denies. With no policy file keep existing local restrictions and reject unsatisfiable explicit lease requirements.

| Worker rule | Required checks from `worker/src/fleet/worker/policy_gate.rs:278–331` |
|---|---|
| ReadPath | Resolve existing path, protect host paths, require read access and applicable files-read lease. |
| EditPath | Reject target symlink, resolve write ancestor, require read **and** write paths because diffs echo content, applicable files-write lease. |
| Traverse | For ls/search require free files, empty deny rules and no protected ancestor or descendant, applicable files-read lease. |
| Shell | Require free exec and applicable shell lease. Clamp timeout to remaining deadline after waiting. Refuse if the minimum runtime would exceed it. Retain sandbox, network TTL and output caps. |

Keep the explicit full-trust checks for existing privileged agent operations. Reject unknown tools before the old catch-all. Preserve secret-file rejection, search exclusion even with ignore rules off, account-root denial even with outside access, bwrap masks and additive project policy. Redact success, error and audit at every outward boundary. Preserve the size cap and worker banner from `admin/agent/helpers.rs:215–225`. Enclose worker/repo content in an untrusted `<data ...>` block at model ingress and escape closing `</data` prefixes ASCII case-insensitively as `<\/data`. Keep programmatic controller frames separate from model presentation.

## 4. Shared operation objects

### Account as the worked example

Move the operation out of `src/account_cli.rs:18–149,273–354` into `harness-agent::ops::account`. CLI and server depend on this library. The root binary remains a parser, human capability provider and renderer. The same factory builds the operation in separate processes. Within a process both bindings can share the same Arc.

```rust
#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum AccountArgs {
    List,
    Usage { name: Option<String> },
    Check { name: Option<String> },
    Role { role: Option<String> },
    Add { name: String, backend: AccountBackend, tags: Vec<String>, no_login: bool },
    Remove { name: String, yes: bool },
    Enable { name: String },
    Disable { name: String },
    Tag { name: String, tags: Vec<String> },
    Priority { name: String, priority: i32 },
    Login { name: String },
    Cli { name: String, args: Vec<String> },
}
struct AccountCall { args: AccountArgs, services: AccountServices }
struct AccountOp;
impl AccountOp {
    async fn execute(&self, call: AccountCall) -> Result<AccountReply, AccountError>;
}

// Composition sketch. Each factory installs its own decoder, gate and projection.
let op: Arc<dyn Tool<AccountCall>> = Arc::new(AccountOp);
cli.register(account_cli_binding(op.clone(), human_cli_policy(), cli_services)?)?;
main.register(ServerOpDescriptor::<Main, _>::new(
    account_main_binding(op, account_views), main_account_policy()
).guard(&server_services)?)?;
```

`AccountOp::call` delegates to `execute` and serializes the same sanitized `AccountReply` for both surfaces. Derive the action schema from one tagged union. Project only permitted branches, pruning unreachable definitions. Keep shared field defaults and reply layout identical. A CLI parser can map existing subcommands into that union, including interactive login as part of add. CLI `--json` and `usage -v` select presentation. Preserve priority/name ordering, usage windows, routing weights and candidate reports. Keep existing feature gating for CLI account (`client` or `server`).

| Action | Human CLI binding | Main binding |
|---|---|---|
| list, usage, check, role view | Read through operator services | Explicitly admitted read-only views, no credential or command handles |
| add, remove, enable, disable, tag, priority, login | HumanOnly plus domain checks, including remove confirmation and interactive local ChatGPT device login | Omit from schema and deny via HumanOnly on direct or nested calls, with zero prompts |
| native account CLI and arbitrary trailing args | Human-only interactive launch | Deny, including FullAuto |

For example, a CLI `account usage dev --json` and Main `{"action":"usage","name":"dev"}` both prepare `AccountArgs::Usage { name: Some("dev".into()) }`. The CLI renderer pretty-prints the shared reply. A Main `priority` invocation fails during admission, even if the caller bypassed discovery. Keep the mutation branch classified HumanOnly as a second check.

Use `ByAction` on the typed command. Give Main only a read service. A mutator also requires a private human capability, absent from that service. Retain subagent-depth refusal, human-controlled Telegram private Admin step-up exceptions only where already implemented, provider environment scrubbing and strict isolation. Depth zero or a claimed human flag alone cannot grant rights. Admin HTTP remains summary/strategy only.

**Read semantics matter.** `accounts/usage.rs:953–1047,1231` can refresh credentials and write cache. `accounts/isolation.rs:113–128` can run provider checks. For Main, supply sanitized snapshots from the trusted account service, including freshness and explicit unavailable status on cache miss. CLI can request live collection through its trusted service. Feed the same projection and rendering code. Strip native provider output, paths, raw errors, credentials and login material. Never hand an agent the store or allow a read to trigger login. Pin output equality with the same snapshot. Review any CLI JSON compatibility change from raw provider fields with fixtures.

### Two other pairs

- **`docs check`** — Extract `DocsCheckOp` and `DocsReport { issues, errors, warnings, exit_code }` from `src/docs_cli.rs:554–705`. CLI retains `--root .` and `--strict` (warnings fail in strict mode). Main uses a worker proxy with a project-relative root. Bind the checker to guarded traversal, link resolution and a trusted, constrained repository freshness reader. The current checker starts Git processes. Require explicit support for that step and its execution policy. Reject unsupported workers instead of silently skipping freshness or treating arbitrary subprocesses as pure reads. Place the reusable checker in an opt-in core module with explicit repository-reader injection. Enable it for CLI and capable workers only. Keep this additional capability outside the five-tool lite baseline.
- **`role`** — Extract `RoleOp` and a typed report from `src/main.rs:2554–2606`. Reuse the candidate evaluator and report behind `account.role` and verbose usage. Empty CLI args show the report, `<role> list` selects a view. Main receives report/list only. Parse add/remove/move/clear/migrate and settings edits into human-only branches. Never feed model text into the CLI command interpreter or save path.

## 5. Shared Clap, Serde and schema contracts

Use Neon's derive approach. One declarative `workspace_tools!` invocation in core lists each variant, public name, Args type, binding, group, surfaces and worker rule. Expand it into descriptors, a derived `WorkspaceCommand` subcommand enum and its conversion to a canonical dispatch request. Each generated variant contains `#[command(flatten)] args: $args`. Flatten that enum once into root `ToolSubcommand` alongside agent subcommands. Keep parent `--cwd` and `--allow-outside-workspace` in the adapter. No dynamic Clap builder, second handwritten variant list or per-tool CLI dispatch arm.

```rust
use serde::{Deserialize, Serialize};
use schemars::JsonSchema;

#[derive(Debug, Clone, Default, clap::Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    pub path: String,
    #[arg(long)]
    #[schemars(range(min = 1))]
    pub offset: Option<usize>,
    #[arg(long)]
    #[schemars(range(min = 1, max = 2000))]
    pub limit: Option<usize>,
    #[arg(skip)]
    #[schemars(range(min = 40, max = 10000))]
    pub max_line_chars: Option<usize>,
}

#[derive(Debug, Clone, Default, clap::Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellArgs {
    #[arg(skip)]
    pub command: String,
    #[arg(skip)]
    pub cwd: Option<String>,
    #[arg(skip)]
    #[schemars(range(min = 100, max = 300000))]
    pub timeout_ms: Option<u64>,
    #[arg(skip)]
    #[schemars(range(min = 1024, max = 262144))]
    pub max_output: Option<usize>,
    #[arg(skip)]
    pub sandbox: Option<bool>,

    #[arg(value_name = "COMMAND", required = true, num_args = 1..)]
    #[serde(skip)]
    #[schemars(skip)]
    pub words: Vec<String>,
    #[arg(long)]
    #[serde(skip)]
    #[schemars(skip)]
    pub timeout_secs: Option<u64>,
}

impl ShellArgs {
    fn from_cli(mut self) -> Self {
        self.command = std::mem::take(&mut self.words).join(" ");
        self.timeout_ms = self.timeout_secs.take().map(|s| s.saturating_mul(1000));
        self
    }
}
```

Run CLI normalization **only** for Clap input. For example, the read row emits `Read { #[command(flatten)] args: ReadArgs }` inside the derived enum. Root includes `#[command(flatten)] Workspace(WorkspaceCommand)` once. The macro uses identity by default and takes a normalizer in the same row for exceptions. JSON keeps the command string and millisecond timeout untouched. Serde requires `command` and rejects CLI-only keys. Use `skip_serializing_if = "Option::is_none"` on optional fields in production and project optional schema properties as omittable with the existing non-null wire types. Snapshot required fields, descriptions, limits, defaults and `additionalProperties: false` against `core_tool_schemas()`. Derive the schema with `schemars::schema_for!` once per contract. Explicitly validate the accepted input at the boundary. Schemars alone performs no runtime validation.

- `src/main.rs:1000–1028,1960–2008` keeps read path positional and offset/limit optional. CLI has no `--max-line-chars`. Preserve execution defaults 1/200/500 and documented clamps. Shell joins words with one space, retains saturating seconds conversion and leaves cwd, sandbox and max_output unset. Update Rust struct literals for the two skipped fields with `..Default::default()` during S6.
- CLI edit maps `--old` and `--new`, sets `create_if_missing = Some(true)` only there and leaves batch/overwrite/hash fields unset. Preserve JSON edit defaults. Keep optional ls path, search `-C/--context`, explicit false CLI booleans and unset `respect_ignore`. Validate conflicting combinations and reject malformed privileged calls before approval. Preserve local clamping for existing numeric CLI inputs.

## 6. Ownership and builds

| Location | Owns |
|---|---|
| `harness-core::tools` | Tool metadata, typed Args, schemars derives, decorator contracts, workspace factories, `CORE_WORKSPACE_TOOLS` (ls/read/edit/shell/search), guard and worker rules. Core already uses Clap. Add schemars with derive support as a shared dependency and measure lite build cost. Keep existing fleet frames, leases and scope types here. |
| `harness-agent` | Agent factories, aliases, conditional offers, ACP adapters, MCP selection, account/role operation objects and read service contracts. No dependency on root or server. |
| `server` | Privileged registry proof, operation bindings, principal and mode resolution, RBAC, broker, authenticated worker adapter, Admin HTTP/MCP, Main and Telegram projections. Native client and root adapters depend downwards. |
| `worker`, `worker-lite` | Actual local policy, paths, leases, runtime availability, approval transport and RPC. Gate agent imports, registration, handlers and relays with `#[cfg(feature = "acp")]` in worker. |
| `harness-wire` (S3) | Small serde/serde_json crate for sanitized bearer Admin HTTP, controller RPC and native Rust client DTOs, including Neovim bridge mappings. Start with `TokenView` and value enums. Keep stores, authentication, secret-bearing one-shot responses and internal events server-local. No browser target. |

Keep the root `worker` feature forwarding `worker/acp`. The worker crate's default features are `acp` and `shell-pty`. Only `acp` pulls optional `harness-agent`. Standalone `worker-lite` uses `worker` with defaults disabled, without agent, wire, PTY, skills or scope support. Derive advertisement from the compiled factories intersected with config and runtime support. Replace the negative `cfg!` filter in `worker/managed.rs:238–251`.

A parser may recognize historical names for diagnostics. With ACP off, no ACP factory, schema, executor or relay is linked or callable. Keep `workflow-core` free of I/O and internal dependencies. Localize external types at real boundaries. JSON remains appropriate for open arguments and generated schemas.

## 7. Migration and acceptance gates

S1 fixes existing drift independently. S3 pins managed, CLI and legacy token fixtures, including missing/null and unknown values, before sharing DTOs. Each slice below updates its owning API documentation and independent inventory fixtures. Compare hand-selected expected behavior with actual discovery **and invocation**. Two views generated from the same list cannot detect a missing entry.

### S4 · Prove the vertical read path

- Introduce core contracts, the workspace inventory macro and the derive-based CLI. Migrate read through CLI, local MCP, ACP, help and worker-lite. Bridge the remaining four through explicit legacy entries during migration. Never retry a rejected migrated name through legacy dispatch.
- Use one ACP classifier for `session/request_permission`, `harness/tool_call` and Plan (`acp/callbacks.rs:893,1299,2236`), preserving id-only lookup, nested Codex arguments, exact server-name recognition, toolset restrictions, disabled built-ins, skill-edit prompts and single-use argument-bound preapproval. Plan never prompts or honors previous always-grants. Keep reads, fleet list and forced-Plan children, preserving advisor semantics. AutoRead uses the same worker read rule for nested fleet tools. The two child checks disagree on explicit `ask` today. Use the stricter path, auto-allowing only omitted/auto-read/plan or valid advice. Reject invalid permission values.
- Assert read output parity including hash, CRLF, offset and truncation. Reject hidden direct and alias calls, collisions, path escapes, symlink escapes, protected files, stale grants and spoofed metadata. Prove a second read-like fixture needs only a descriptor row and executor including its Args. Stop migration if a CLI, permission, help or toolset list still needs editing.

### S5 · Bind workspace reads to workers

- Land the guarded server proxy and shared nested fleet admission **before** advertising proxies. One new opted-in fixture must reach Main with zero server edits. Assert the authenticated worker receives the call and a server-host filesystem spy records zero workspace accesses, including on failure.
- Test disconnected/replaced workers, mixed fan-out, changed project roots, missing scoped-call capability, alias and nested bypasses, token tool/action mismatches, project escape, unsupported build and grants revoked during approval. Require zero prompts for invalid or unauthorized targets and zero execution on denial. Check worker report caps, redaction, mixed-case closing-tag escaping and preserved controller framing.

### S6 · Complete workspace and agent coverage

- Migrate ls, edit, search and shell. Verify CLI/JSON defaults, overflow, timeouts and sandbox behavior. Exercise read-only versus write leases, edit lacking read access, traversal with protected descendants, ignored secret paths, wrong lease triple, expiry/revocation while waiting, one-use accounting and shell deadline enforcement.
- Migrate subagent, fleet, inbox, knowledge, telegram_reply, scope_request, design, skill_read, container, web and browser. Preserve `acp/mod.rs:1990–2065` offer predicates, parent allowlists, depth, design restrictions, skill integrity and project egress policy. Reject absent sinks and injected extra-tool names. Subagents cannot inherit Telegram reply. Keep opaque single-project `OriginRef`, no model-selected chat, silent unauthorized denial and no Notify approval buttons.
- Test full and standalone lite construction. Lite advertisement is a subset of the five core tools. In lite Ask only shell can forward exec approval, other calls deny. Verify no ACP names callable, no agent dependency, and `skills=false`, `scope=false`.

### S7 · Replace server switches and land shared operations

- Migrate autonomous reads first, then scoped operations, then privileged actions and the broker. Replace `MAIN_TOOL_NAMES`, schema lists, `required_approval`, partial prevalidation, dispatch arms, mode denylists and hard-coded directive inventories with descriptors. Keep Admin bridge authentication and distinct profile projections. Compile-fail tests reject a raw Arc, missing policy, wrong surface proof and local workspace binding.
- Exercise every matrix cell with independent expected actions. Test unknown action/extra field/missing target before enqueue, live mode changes, both restart downgrades, AutoSafe persistence, incorrect HTTP confirmation, invalid Telegram step-up, lower-level approval **and denial**, system versus human turns, backend switch, cancellation after approval, stale epoch and duplicate resolution. Verify no unrelated worker auto-resolution, scope application failure, and `admin_events_receiver_count() == 0`.
- Test broker hash, origin, expiry, cancellation, duplicate claim and retired batches. Require a real broker state transition for eligible FullAuto and pending status for AutoAll. Test Main token list only, Admin protected tokens, update config rejection, account and role parity on fixed snapshots, every human-only mutation under FullAuto, and no credential access or provider launch on Main. Exercise docs strict exit codes, project-bound links and unavailable freshness support. Scan model output, errors, audit, history and SSE for synthetic secret sentinels.

For implementation patches run the repository gates in order — format check, workspace all-targets check, standalone no-default worker check, standalone worker-lite check, affected tests (workspace tests for large changes), headless Neovim if touched, and documentation check. Verify lite's dependency graph independently because workspace feature unification can mask regressions.

## 8. Questions for approval

> **Approved by the user on 2026-12-14 with the proposed defaults:** (1) explicit `worker_` prefix for Main Agent remote tools; (2) shared account health/usage views read the latest sanitized snapshot and show its age or "unavailable"; (3) legacy `fleet` keeps authorized multi-worker fan-out with every target pinned, new proxies are single-target; (4) FullAuto resolves only newly submitted eligible broker requests, pending Ask-era requests need a separate review.


1. Should Main use `worker_read`-style names for remote tools? Proposed default is the explicit worker prefix.
2. Should shared Main account health and usage views always use the latest sanitized snapshot? Proposed default is yes, with age or unavailable status.
3. Should the legacy Main fleet tool retain authorized multi-worker fan-out? Proposed default is yes, with every target pinned. New proxies are single-target.
4. Should FullAuto also resolve broker requests submitted earlier in Ask? Proposed default is only newly submitted eligible requests until a separate review of pending broker origins.
