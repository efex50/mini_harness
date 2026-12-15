<!-- S7 design by Astra (gpt-6.3-astra), 2026-12-15, read-only review. Sign-off items in §5 pending user decision. -->

# S7 — Server operation registry

**Recommendation:** introduce a server-owned, profile-specific registry built exclusively from `Guarded` operations. Make validated, typed actions the input to approval classification. Preserve existing autonomous operations explicitly, eliminate implicit authorization, and reuse S5 for remote execution.

The current inventory contains **15 static Main tools, five generated worker proxies, three base Admin tools and three additional Admin offerings**, with significant overlap between profiles.

## 1. Current-state map

All abbreviated paths below are relative to `crates/server/src/`.

| Key | File | Responsibility |
|---|---|---|
| M | `main_agent/tools.rs:97–128,195–385` | Main inventory and schemas |
| A | `admin/tools.rs:9–24,34–206,541–550` | Admin inventory, optional tools and MCP profile selection |
| D | `admin/agent/tools.rs:91–306` | Name admission, classification and dispatch |
| P | `main_agent/tools.rs:454–470,764–831` | Main approval classification and partial prevalidation |
| V | `admin/agent/helpers.rs:43–119` | Admin normalization, validation and token mutation detection |
| R | `admin/tools.rs:450–497` | Read-only classification |
| G | `admin/agent/guards.rs:21–104,160–237,278–339` | G11, pending resolution, provenance and token protection |
| F | `main_agent/mod.rs:93–127,826–883` | Main automatic approval rules and mode changes |
| W | `main_agent/workspace.rs:71–128,139–219,286–304` | S5 worker admission, policy and guarded dispatch |
| T | `fleet/server/worker_target.rs:297–385,600–786,818–1024` | Worker rules, scopes, target authorization and recheck |

### Profile exposure

- **M — Main:** `AdminToolPolicy::main()`. Includes Telegram prompts explicitly routed to Main.
- **A — ordinary Admin MCP:** base tools plus `inbox`, optional `ask_human`, and `telegram` when the bridge is available.
- **T — isolated Telegram AdminAgent:** ordinary Admin inventory with `ask_human` enabled, global autoapprove seeding disabled, and no Main proxies.
- **Human Telegram commands:** separate command and callback handlers. Their capabilities must never be inherited through MCP registration.

Sources: `admin/agent/types.rs:5–45`, `admin/agent/session.rs:265–271,878–889`, `telegram/session.rs:87–146`, `telegram/dispatch.rs:1648–1653`.

The `telegram_safe` MCP option is currently a compatibility no-op (`A:19–21`). Isolated Telegram therefore inherits the ordinary Admin token mutation surface, subject to its guards.

## 2. Complete effective approval matrix

This table describes **current effective behavior for valid calls**, including the early autonomous paths that bypass `MainApprovalMode::allows`.

- **Run** — autonomous, without an agent approval.
- **Ask** — eligible human approval required.
- **Auto** — automatic approval if G11 and admission checks succeed.
- **Broker** — separate provisioning decision.
- **Deny** — unavailable through that profile.
- Required level means approval level. Independent caller, target and worker authorization still apply.

### Main operations

| Operation | Actions | Required | Autonomous | Ask | AutoSafe | AutoAll | FullAuto | Schema → execution |
|---|---|---|---|---|---|---|---|---|
| `admin_tokens` | `list` | — | Yes | Run | Run | Run | Run | M:203–208 → D:158–163,241 → G:278–288 |
| `admin_tokens` | `freeze`, `unfreeze`, `revoke`, `create`, `rotate` | Forbidden | No | Deny | Deny | Deny | Deny | D:158–163 |
| `fleet` | `list` | — | Yes | Run | Run | Run | Run | A:75–136 → D:783–787 |
| `fleet.tool` | `ls`, `read`, `search` | — | Yes | Run | Run | Run | Run | A:75–136 → D:140–157,554–665 → W |
| `fleet.tool` | `edit`, `shell`, `subagent` | Operator | No | Ask | Ask | Auto | Auto | Same route → T:304–385 |
| `fleet` | `exec` | Operator | No | Ask | Ask | Auto | Auto | A:75–136 → W:107–126 |
| `fleet` | `prompt` | Operator | No | Ask | Ask | Auto | Auto | A:75–136 → D:835–858 |
| `worker_ls`, `worker_read`, `worker_search` | Direct call | — | Yes | Run | Run | Run | Run | M:133–178 → D:554–665 |
| `worker_edit`, `worker_shell` | Direct call | Operator | No | Ask | Ask | Auto | Auto | Same |
| `ask_human` | Question and options | — | Yes | Run | Run | Run | Run | M:209–222 → M:628–648 |
| `provision` | `request` worker or reactivate | Admin broker | Submission only | Broker | Broker | Broker | Broker¹ | M:223–237 → M:653–706 |
| `provision` | `status`, `cancel` | — | Yes | Run | Run | Run | Run | M:687–695 |
| `update_request` | `request` source or binary | Admin | No | Ask | Ask | Ask | Auto | M:238–254 → M:711–759 |
| `project` | `list`, `show`, `create`, `pause`, `annotate`, `approvals_list` | — | Yes | Run | Run | Run | Run | M:255–268 → M:833–936 |
| `project` | `archive` | Admin | No | Ask | Ask | Auto | Auto | M:255–268 → M:908–919 |
| `handoff` | `list`, `start`, `status`, `cancel`, `reply`, `transcript` | — | Yes | Run | Run | Run | Run | M:269–293 → M:938–1065 |
| `main_memory` | `list`, `read`, `write`, `delete` | — | Yes | Run | Run | Run | Run | M:294–299 → M:1279–1309 |
| `knowledge` | `index`, `search`, `get`, `upsert`, `link`, `unlink`, `links`, `delete`, `refresh` | — | Yes | Run | Run | Run | Run | M:300–345 → M:1311–1317,1369–1709 |
| `bug_report` | `report`, `list`, `show` | — | Yes | Run | Run | Run | Run | M:346–362 → M:1896–2128 |
| `schedule` | `create`, `list`, `cancel` | — | Yes | Run | Run | Run | Run | M:363–374 → M:1100–1167 |
| `diagnostics` | `overview`, `worker_logs`, `handoff_detail`, `config` | — | Yes | Run | Run | Run | Run | M:375–380 → M:1169–1277 |
| `telegram` | `status`, `get_commands`, `list`² | — | Yes | Run | Run | Run | Run | A:177–214 → M:621–627 → A:217–264 |
| `telegram` | `notify` | — | Yes | Run | Run | Run | Run | Same |
| `telegram` | `set_commands`, `force_sync_commands` | Admin | No | Ask | Ask | Auto | Auto | Same |
| `skill_read` | Indexed skill ID | — | Yes | Run | Run | Run | Run | M:382 → M:612–620 |
| `inbox` | `peek`, `read` | — | Yes | Run | Run | Run | Run | A:172 → D:244–261 → `main_agent/mod.rs:1661–1694` |

¹ **Provision discrepancy:** FullAuto currently permits the tool by name, but `broker.request()` creates `PendingHuman`. No automatic broker decision follows. The approved S2 design requires a real FullAuto transition for newly submitted eligible requests only (`repo-backbone-design.md:190–192,429`).

² `telegram.list` is implemented as a status alias but omitted from its schema.

Additional constraints:

- Worker reads require Viewer-level worker authority and `tool` scope. Edit, shell and subagent require Operator plus `edit`, `exec` and `subagent` scope respectively.
- `ask_human` still waits for an answer.
- `schedule.cancel` requires creator or Admin (`M:1144–1153`).
- `handoff.reply` accepts only direct workflows. Design adoption remains human-only (`M:1022–1032`).
- Main inbox reads are identity-filtered. `read` consumes messages.

### Ordinary Admin and isolated Telegram

Main modes have no authority over either profile. The following four mode columns deliberately remain identical.

| Operation | Actions | Profile | Required | Autonomous | Ask | AutoSafe | AutoAll | FullAuto | Schema → execution |
|---|---|---|---|---|---|---|---|---|---|
| `admin_tokens` | `list` | A,T | — | Yes | Run | Run | Run | Run | A:36–54 → G:278–288 |
| `admin_tokens` | `freeze`, `unfreeze`, `revoke` | A,T | Admin | No | Ask | Ask | Ask | Ask | A:36–54 → G:213–237,278–339 |
| `admin_tokens` | `create`, `rotate` | A,T | Forbidden | No | Deny | Deny | Deny | Deny | G:219–222 |
| `admin_connections` | `list` | A,T | — | Yes | Run | Run | Run | Run | A:55–74 → D:726–732 |
| `admin_connections` | `disconnect` | A,T | Operator | No | Ask | Ask | Ask | Ask | D:733–753 |
| `fleet` | `list` | A,T | — | Yes | Run | Run | Run | Run | A:75–136 → D:783–787 |
| `fleet.tool` | `ls`, `read`, `search` | A,T | — | Yes | Run | Run | Run | Run | R:469–497 → D:811–834 |
| `fleet.tool` | `edit`, `shell`, `subagent` | A,T | Operator | No | Ask | Ask | Ask | Ask | Same |
| `fleet` | `exec`, `prompt` | A,T | Operator | No | Ask | Ask | Ask | Ask | D:788–810,835–858 |
| `inbox` | `peek`, `read` | A,T | — | Yes | Run | Run | Run | Run | A:172 → D:244–261 |
| `ask_human` | Question and options | A opt-in,T | — | Yes | Run | Run | Run | Run | A:138–171 → D:682–724 |
| `telegram` | `status`, `get_commands`, `list` | A,T with hub | — | Yes | Run | Run | Run | Run | A:177–228 → D:262–268 |
| `telegram` | `notify`, `set_commands`, `force_sync_commands` | A,T with hub | Admin | No | Ask | Ask | Ask | Ask | A:229–264 → D:262–268 |
| Main-exclusive operations and direct `worker_*` | All | A,T | Forbidden | No | Deny | Deny | Deny | Deny | D:101–126 |

The ordinary Admin token mutation guard requires an Admin **prompter and approver**, excludes CLI Admin and admin-panel tokens, and repeats its protection before execution.

Shared schemas come from `crates/harness-agent/src/tools/inbox.rs:74–110` and `crates/harness-agent/src/skills/tool.rs:15–28,72–86`.

### Worker/RMM operations outside MCP

There is no `workers` or `rmm` tool in either MCP inventory. These are separate HTTP operations. Registering them on Main implicitly would expand authority.

| Existing HTTP operations | Minimum HTTP role | Source |
|---|---|---|
| Worker list, inventory, usage, device-owner list | Viewer, filtered | `admin/rbac.rs:78–81,107–118` |
| Worker metadata patch, drain/undrain, prompt, exec, cancel, stream, logs, processes/list/kill, sessions/list/show/resume/terminate, files/list/download, inventory collection | Operator | `admin/api/routes_workers.rs:130–186`, `admin/api/routes_worker_ops.rs:14–452` |
| Worker tags, config, shutdown/restart, forget, approve/reject, freeze/unfreeze/revoke/reactivate, install command, leases, file upload/copy | Admin | `admin/rbac.rs:124–175`, `admin/api/routes_workers.rs:37–304`, `routes_worker_ops.rs:83–89,453` |
| Jobs list/create/delete | Operator | `admin/rmm_api.rs:706–725` |
| Accounts summary/strategy, role candidates get/update, groups and webhooks list/create/delete, device-owner assignment | Admin | `admin/rmm_api.rs:699–705,726–781`, `admin/rbac.rs:204–209` |

**S7 treatment:** retain existing HTTP authorization and explicit surface separation. Shared domain implementations may have HTTP bindings. None automatically becomes an agent offer.

### Approval resolution today

| Path | Current behavior |
|---|---|
| Immediate | `D:323–385` checks required level, Main profile and live mode. Worker gates independently recognize AutoAll/FullAuto. |
| Pending | `D:387–494` stores view and reply channel, awaits approval with timeout and audits resolution. |
| Human G11 | `G:21–54` refuses both approval and denial below `required_level`, leaving the entry pending. |
| Mode change | `F:850–864`, `G:70–104` reevaluate pending entries using stored view arguments and current prompting level. |
| Session lifetime | `admin/agent/bridge.rs:184–224,264–270`, `D:73–77,131–139,221–227` check bridge authentication, epoch, generation and cancellation. |
| Worker FullAuto | `fleet/server/approvals.rs:462–488,550–644,649–716` handles eligible new and pending Main-origin requests, including scope. |

**Important:** AutoSafe currently adds no effective automatic approval for a valid gated Main action. Its allowlist describes operations that already bypass the gate. Preserve that behavior.

## 3. Inconsistencies and fail-open cases

| Priority | Finding | Evidence |
|---|---|---|
| P0 | Unknown Main action receives `None`. Most executors eventually reject it, but classification itself grants autonomous status. | P:454–470 |
| P0 | AutoAll automatically includes any newly registered Main tool unless explicitly excluded. FullAuto checks membership alone. | F:115–125 |
| P0 | Pending resolution uses display arguments and the current active principal, without an immutable per-request authority binding. | G:70–104, `admin/agent/types.rs:79–86,112–121` |
| P0 | Non-worker auto-resolution falls back to the FullAuto enabler whenever the prompting principal is missing. Missing provenance is indistinguishable from a trusted internal turn. | D:334–341 |
| P0 | Generic execution rechecks turn lifetime, but lacks comprehensive live grant, target, mode and approval-source revalidation. The token guard is a partial exception. | D:221–242, G:278–283 |
| P0 | Provision submits without a generic approval in every mode. FullAuto never advances the broker. Status/list and cancellation lack explicit origin authorization in the Main adapter. | M:653–706, `provision.rs:241–370,397–438` |
| P0 | General approval views receive raw arguments. Summaries truncate raw JSON before structured redaction. Both event channels receive the emitted payload. | D:187,215,399–419, V:132–141, `admin/agent/session.rs:278–290` |
| P0 | `knowledge.refresh` can interpret a worker-reported cwd as a server filesystem path. | M:1631–1657 |
| P1 | Unknown token actions, nonexistent token IDs, invalid Telegram actions/commands and absent hubs can reach approval before failing. | V:105–118, D:177–215, A:217–264 |
| P1 | Ordinary Admin fleet calls and Main `fleet.prompt` validate only basic fields before approval. Worker selection and deeper validation happen later using internal controller transport. | V:68–89, D:756–858, `fleet/server/ctl_ops.rs:598–693` |
| P1 | Action normalization varies. Missing, null, blank and malformed actions sometimes become `list` or `overview`. Main Telegram `notify` classification is case-sensitive while execution normalizes. | M:454–466,1169–1174, A:450–463, V:47–60 |
| P1 | Schema and execution disagree on omitted actions, Telegram `list`, Main `notify`, update approval wording and retired `build_web`. | M:180–192,239–245,270,377,498–501, A:177–186 |
| P1 | ACP recognizes the union of profiles. Its profile check excludes only worker proxies. Authenticated dispatch is stricter. | A:266–284,370–447, `admin/agent/bridge.rs:14–15,136–137` |
| P1 | Update executor reconstructs approval attribution from the current mode. Source HEAD and cleanliness are checked after approval. | M:728–745, `update/apply.rs:183–203` |
| P1 | Legacy nested subagent server validation checks object shape and reserved keys, leaving action-specific checks downstream. | T:786–808 |
| P1 | `inbox.read` is classified as read-only although it drains messages. `bug_report.report` may launch configured autofix under a synthetic Admin origin. | R:485, M:1994–2022 |

The `knowledge` manager adapter also needs nested `links[].target_project_id` enforcement alongside its existing top-level project checks (`M:1319–1356,1436–1448`).

## 4. Proposed design

### 4.1 Types and construction

Add `crates/server/src/ops/` and reuse `harness-core/src/tools/contract.rs:71–185,213–282` unchanged.

```rust
enum Threshold {
    Safe,
    All,
    FullOnly,
    Never,
}

enum ApprovalRequirement {
    Autonomous,
    Prompt {
        level: AdminLevel,
        threshold: Threshold,
    },
    BrokerManaged {
        level: AdminLevel,
        threshold: Threshold,
    },
    HumanOnly,
}

struct ServerOpDescriptor<S, A> {
    binding: ServerBinding<A>,
    policy: Arc<dyn ApprovalPolicy<Prepared<A>, ApprovalRequirement>>,
    surface: PhantomData<S>,
}

struct Prepared<A> {
    args: A,
    binding: InvocationBinding,
    target: AuthorizedTarget,
    digest: ArgsDigest,
    summary: RedactedSummary,
    receipt: OnceLock<BoundDecision>,
}

struct ByAction<A>(
    fn(&A) -> Result<ApprovalRequirement, Denied>
);
```

- Seal `ServerSurface` with `Main`, `AdminMcp` and `TelegramAdmin` markers.
- Keep descriptor fields, binding constructors, proof constructors and raw executors private.
- Require `new(binding, policy)`. No `Default`, optional policy or raw-tool registration.
- Use typed action enums with exhaustive matching. `ByAction` implements the existing `ApprovalPolicy` trait.
- Represent absence of an approval by explicit `Autonomous`. Unknown actions produce `Err`.
- Keep access classification separate from approval requirements. Autonomous writes remain identifiable as writes.

Example:

```rust
fn project_policy(a: &ProjectAction)
    -> Result<ApprovalRequirement, Denied>
{
    use ProjectAction::*;

    Ok(match a {
        List | Show { .. } | Create { .. } | Pause { .. }
        | Annotate { .. } | ApprovalsList =>
            ApprovalRequirement::Autonomous,

        Archive { .. } => ApprovalRequirement::Prompt {
            level: AdminLevel::Admin,
            threshold: Threshold::All,
        },
    })
}
```

### 4.2 Guarded execution

```rust
impl<A> Gate<Prepared<A>, ApprovalRequirement> for ServerGate<A> {
    // Existing BoxCall signatures from contract.rs:111–128.
    // prepare -> resolve -> recheck
}
```

Use the actual core lifecycle:

```text
authenticated bridge
  → profile-specific offer lookup
  → Guarded.prepare
  → ApprovalPolicy.classify
  → ServerGate.resolve
  → ServerGate.recheck
  → private Tool<Prepared<A>>::call
```

`CallCtx` currently carries only an optional workspace guard. `Decision` is an opaque marker. Keep provenance and decision detail in server-owned invocation state. Construct an invocation-bound gate using `CallCtx::without_workspace()`, following S5's one-shot gate pattern.

The executor receives only the exact prepared argument value and a validated, single-use receipt.

### 4.3 Preparation contract

`prepare(...) -> BoxCall<Result<Prepared<A>, Denied>>` must complete these checks before creating any generic approval or broker request:

1. Verify profile, current offer, bridge identity, active turn, epoch, cancellation and trusted provenance.
2. Decode one strict action-specific input. Reject unknown fields, invalid types, conflicting arguments and injected authority fields.
3. Resolve and authorize all targets against live state.
4. Perform non-consuming worker preflight where applicable.
5. Bind canonical arguments, target identities, grants and configuration revisions.
6. Produce a separately redacted summary.

Operation-specific requirements:

| Family | Preparation checks |
|---|---|
| Provision | Supported kind, name, tags, profile, normalized TTL, capacity, reactivation eligibility and request ownership |
| Update | Configured repository, source cleanliness and pinned HEAD, pull policy, binary allowlist, paired hashes and install configuration |
| Tokens/connections | Existing eligible target, protected-token exclusion, Admin prompter for mutations, valid live connection |
| Project/handoff/schedule | Project authority, valid state transitions, worker scope, handoff ownership and workflow, pending ask, schedule creator/Admin |
| Telegram/ask | Active transport, configured eligible recipients, valid command bodies, options and limits |
| Knowledge/diagnostics | Authorized project and worker, nested link scope, validated slug and path, no server-local workspace fallback |
| Fleet/proxies | S5 admission, action/tool scope, pinned selector membership, worker connection, capabilities, policy and lease preflight |
| Inbox/skills/memory/bugs | Correct identity, indexed skill and budget, storage limits, rate limits and configured availability |

Keep defaults only where deliberately supported, including omitted fleet action, handoff list and diagnostics overview. Explicit malformed values must fail.

### 4.4 Approval resolution

Use one resolver for immediate decisions and mode-change processing.

| Requirement | Ask | AutoSafe | AutoAll | FullAuto |
|---|---|---|---|---|
| Autonomous | Run | Run | Run | Run |
| Prompt / Safe | Ask | Auto | Auto | Auto |
| Prompt / All | Ask | Ask | Auto | Auto |
| Prompt / FullOnly | Ask | Ask | Ask | Auto |
| Prompt / Never | Ask | Ask | Ask | Ask |
| Broker / FullOnly | Broker | Broker | Broker | Bound auto-decision |
| HumanOnly from agent | Deny | Deny | Deny | Deny |

No existing gated action needs `Safe` initially.

Replace `PendingApprovalEntry` with a private binding containing:

- Unique request and invocation IDs.
- Canonical operation, typed action, argument digest and target digest.
- Profile, original principal, effective grants and required level.
- Bridge identity, session epoch, turn generation and expiration.
- Decision source, human approver or mode enabler, and mode generation.
- Separate sanitized public view.

**G11:** insufficient human level leaves the request pending for both approve and deny. Automatic decisions use the original human prompter’s live authority. Only a positively identified internal turn can use a live FullAuto enabler. Missing human provenance fails closed. S5's stricter real-principal requirement for worker calls remains intact.

Before dispatch, consume the receipt once and recheck the binding against current state. Serialize the final authorization check with mutation or dispatch at the owning service. Never hold registry or pending locks across a human wait.

### 4.5 Provision broker

Keep `provision.request` as `BrokerManaged(Admin, FullOnly)`.

1. Validate and normalize without inserting a request.
2. Submit exactly one broker request.
3. Bind its ID, server-created origin, expiry and existing canonical SHA-256 of `[kind, name, ttl_secs]`.
4. Under eligible live FullAuto, decide that exact newly created request atomically.
5. Otherwise retain `PendingHuman`.
6. Never automatically sweep earlier pending broker requests.
7. Preserve human Admin one-time claim, remote enrollment approval and worker binding.

Relevant code: `provision.rs:241–370,440–536`, `admin/main_api.rs:69–110`, `telegram/dispatch.rs:3009–3018`.

Require the hash on the agent-bound decision path. Preserve existing independent human API compatibility unless separately reviewed. Return sanitized status only.

### 4.6 Registry, MCP and ACP

Build a validated static catalog and construct guarded execution entries against trusted invocation services.

- Use `Registry::new(ExecutionPlane::Server, reserved_names)`.
- Wrap core `GuardedTool` in a private surface-specific proof.
- Generate IDs such as `server.project`, distinct from wire names.
- Validate unique IDs, names and aliases under trim/ASCII-lower normalization.
- Reserve `worker_` for generated S5 projections. Check every generated proxy against static operations, aliases and agent descriptors.
- Explicitly namespace intentional overlaps such as `server.knowledge` versus `agent.knowledge`, plus `fleet`, `inbox` and `skill_read`. Reject accidental overlaps and cross-profile aliases.
- Derive MCP schemas, names, ACP canonical lookup, directives, action inventories and mode eligibility from the same descriptor factories.
- Preserve strict MCP server-prefix parsing and constant-time bridge authentication. Reject contradictory metadata and direct hidden calls.
- Keep the core parser's legacy Admin tool group as a compatibility projection or parity-tested boundary. Avoid a core-to-server dependency.

For direct proxies and nested fleet operations, reuse S5's `prepare_worker`, non-consuming preflight, `dispatch_guarded`, single-use bound transport and `any_failed` propagation. Extend equivalent target binding to ordinary Admin fleet calls and `fleet.prompt`, preserving their distinct approval policies.

## 5. Security review and sign-off

### Invariants to preserve

| Invariant | S7 enforcement |
|---|---|
| AutoAll cannot bypass provisioning | Broker threshold `FullOnly`, no generic approval shortcut |
| Human-only FullAuto | Admin bearer with exact confirmation or private Telegram Admin DM step-up, revalidated at confirmation |
| Restart safety | AutoAll/FullAuto → Ask, clear enabler, AutoSafe survives, damaged state → Ask |
| G11 | Same level check for approval, denial, immediate automatic and pending automatic resolution |
| Accounts | Agent mutations, priority changes, native provider commands and login always denied, including FullAuto |
| Main tokens | List only, regardless of mode |
| Telegram isolation | No privileged event subscription, no Notify approval buttons, opaque server-owned `OriginRef`, no inherited `telegram_reply` |
| Worker isolation | Preserve project confinement, account-root denial, secret masking, scoped permissions, leases and worker policy |
| Output safety | Redact before storage/publication, bound output, escape closing data tags case-insensitively, retain untrusted envelopes |

Mode entry points: `admin/main_api.rs:455–488`, `telegram/dispatch.rs:969–1015,3223–3245`, `main_agent/mod.rs:654–669,923–952`.

### Explicit tightening decisions requiring sign-off

1. **Strict input validation:** reject malformed action defaults, unsupported aliases, unknown fields, conflicting arguments and retired `build_web` input. Preserve documented omission defaults.
2. **Profile enforcement:** reject ACP recognition of unavailable profile tools, direct hidden calls and unavailable capabilities before approval.
3. **Target authorization:** reject unauthorized, absent, stale or changed targets before prompting. Apply equivalent scope checks to legacy fleet routes and project-bound knowledge operations.
4. **Provision isolation:** restrict status/cancellation to authorized origins, sanitize list output, require bound agent decisions and reject retired batches.
5. **Authority lifetime:** invalidate decisions on changed grants, principal, target, mode generation, backend/session, cancellation or bridge disconnect.
6. **Filesystem isolation:** remove the worker-cwd-to-server-local fallback in knowledge refresh.
7. **Exposure reduction:** remove raw approval arguments from public views and event streams. Validate Telegram recipients before approval.
8. **Privileged indirect effects:** require independently authorized provenance for configured bug autofix handoffs. A synthetic Admin label cannot establish human authority.

**Separate compatibility decision:** implementing FullAuto broker auto-resolution changes today's actual behavior and increases automation. It is already specified by AGENTS.md §3 and the approved S2 decision. It cannot honestly be classified as a fail-closed tightening. Land it as an explicitly identified policy-conformance change with independent tests, limited to newly submitted eligible requests. If the implementation mandate permits exclusively tightening changes, retain pending broker behavior until that exception is confirmed.

Do not add new agent-facing account, role, docs, worker-management or RMM capabilities as a side effect of S7. The approved shared account views can subsequently use sanitized snapshots with freshness metadata, without credential access or provider launch.

## 6. Implementation split

Three disjoint coder slices, all within the server crate. Freeze interfaces first and integrate serially under the repository's same-crate discipline.

| Slice | Exclusive file ownership | Deliverables and tests |
|---|---|---|
| **A — Registry and projections** | New `ops/mod.rs`, `ops/registry.rs`, `ops/policy.rs`, `ops/catalog.rs`, `admin/tools.rs`, server module declaration, `ops/tests/*` | Mandatory policy construction, sealed surface proofs, typed action contracts, generated schemas and ACP recognition. Compile-fail tests for missing policy, raw registration, wrong profile and workspace binding. Collision, schema parity, hidden-call and descriptor coverage tests. |
| **B — Authority and resolution** | `admin/agent.rs`, `admin/agent/{tools,guards,helpers,types,bridge,session,audit_tests}.rs`, `main_agent/mod.rs`, new `ops/gate.rs`, `fleet/server/approvals.rs` | Bound pending decisions, common mode resolver, epoch/turn handling, live authority and execution rechecks. Test every matrix cell independently, G11 approve/deny, mode changes, missing provenance, backend switches, stale bridges, cancellation, duplicate resolution, worker origin and scope failure. |
| **C — Domain bindings and broker** | `main_agent/tools.rs`, `main_agent/workspace.rs`, new `ops/bindings/*`, `provision.rs`, `update/apply.rs`, `fleet/server/{worker_target,ctl_ops}.rs`, dedicated integration tests | Typed preparation and private executors, worker routing parity, provision binding, update pins, project and Telegram target validation. Test zero prompts on invalid input, protected tokens, human-only accounts, broker hash/origin/expiry/replay/claim, AutoAll pending, eligible FullAuto transition and redaction sentinels. |

### Ordering and acceptance

1. **A:** freeze contracts and build the registry behind parity tests.
2. **B:** implement the authority lifecycle and resolver against A's interfaces.
3. **C:** migrate autonomous operations first, scoped operations second, privileged actions and broker last.
4. Remove the old classification, denylist, partial validation and raw-dispatch fallbacks once every operation has a guarded binding.
5. Run the repository verification gates in order, workspace tests, S5 regression tests, HTTP/Telegram human-only mode tests and `admin_events_receiver_count() == 0`.

**Acceptance criterion:** adding a server operation requires one descriptor/binding, a mandatory reviewed policy and its tests. No independent name list, approval switch, mode denylist, schema inventory or ACP recognition edit remains.

This was a read-only design review. No files were modified, and no Cargo or Git commands were run.

## 7. Sign-off decision (2026-12-16, user)

- **Scope reduced to a behaviour-preserving consolidation.** The registry unifies names, schemas, ACP recognition and approval classification into one descriptor per operation, but the current approval behaviour is kept. Tightenings 1–8 in §5 are **not** applied as behaviour changes.
- **No default blocking of new operations.** A newly added operation is not auto-blocked or rejected just because it is missing from a list; AutoAll keeps covering new operations unless a descriptor explicitly excludes them (today's semantics).
- **FullAuto = skip all permissions** (`--dangerously-skip-permissions` semantics): it auto-approves every Main Agent tool and worker approval, **including advancing provision broker requests**. Restart still drops to `Ask`, and enabling it stays human-only (Admin bearer `confirm: "full-auto"` or Telegram Admin DM step-up). Account mutation/login stays human-only in every mode.
- P0/P1 findings in §3 are not filed as `bug/` entries.
