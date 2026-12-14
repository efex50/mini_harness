> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).


## 1. Security decision

- Apply mandatory `bwrap` confinement to **every `BackendPreset::Codex` ACP launch**, including unnamed accounts, Main Agent, subagents, pooled processes and command overrides.
- Apply independently of `account_isolation = dotfiles | strict` and `allow_outside_workspace`.
- Preserve existing account isolation behavior for other backends, interactive login, status and quota probes.
- Use the harness shell sandbox’s filesystem allowlist as the foundation. Never use strict-mode B0 (`--bind / /`) as the Codex security boundary.
- Preserve `codex_mode_for()` as defense in depth.
- Missing bwrap, unsupported platform, invalid paths, incomplete mask discovery or failed mandatory mounts must prevent startup. Never retry unconfined.

## 2. Ordered bwrap specification

Define `U` as canonical host HOME, `W` as canonical `guard.root()`, `R` as the actual accounts root and `C` as the selected Codex configuration directory.

- Named account → `C = R/<validated-name>/codex`.
- Unnamed account → `C = U/.codex`. Ignore inherited `CODEX_HOME`.
- Validate real directory ownership, private permissions and canonical containment. Reject symlink escapes and unsafe workspace overlap with protected locations.

Construct argv in this order. Start with bwrap’s empty filesystem root.

```text
--die-with-parent --new-session --unshare-pid --unshare-ipc --unshare-uts
--ro-bind /usr /usr
--ro-bind-try P P                    # each optional system path below
--dev /dev --proc /proc --tmpfs /tmp
--tmpfs U
--dir U/.local --dir U/.local/bin --dir U/.local/lib
--ro-bind SOURCE DEST                # validated runtime mounts below
--bind W W                           # AutoAll only
--ro-bind W W                        # otherwise, mutually exclusive
--ro-bind P P                        # existing protected workspace paths
--tmpfs P                            # protected data and denied directories
--ro-bind /dev/null P                # denied regular files
--bind C C                           # sole selected profile exception
--chdir W
-- ABSOLUTE_ADAPTER_PATH ORIGINAL_ARGS...
```

- Optional system paths: `/bin`, `/sbin`, `/lib`, `/lib64`, `/etc/ssl`, `/etc/ca-certificates`, `/etc/resolv.conf`, `/etc/hosts`, `/etc/alternatives`, `/etc/nsswitch.conf`, `/etc/ld.so.cache`. Require runtime dependencies actually needed by the selected installation. Prefer CA certificates without private-key directories.
- Keep host networking. Do not pass `--unshare-net` or `--unshare-all`. Codex API access and the loopback TCP MCP bridge require connectivity.
- Never mount host `/`, `/home`, `/tmp`, `/run`, entire `.local`, `.config`, `.ssh`, accounts root or host device tree.
- Resolve `CODEX_ACP_CMD` using existing precedence. Bind its validated executable, resolved symlink target and required package directory read-only, including `U/.local/lib/codex-acp` when applicable.
- Support `U/.local/bin/codex`, its resolved executable/package, required Node interpreter and musl loader. Preserve executable aliases and relative package layout. `C/packages` is covered by `C`.
- Bind `std::env::current_exe()` read-only at the exact path advertised by `mcp_server_stdio`. Never expose its parent directory merely to provide the proxy.
- Omit entire `~/.cargo` and `~/.rustup` mounts initially. Cargo may contain credentials. Use harness MCP shell for Rust builds. Future native toolchain support requires separately vetted runtime-only mounts.
- Reject runtime paths overlapping forbidden directories. Reject broad custom interpreter/package mounts. Validate every mount destination against symlink traversal.
- Reuse existing `.git/hooks`, `.git/config`, skill and secret-policy protections. Mask accounts, Telegram data, harness configuration and runtime socket directories if reachable through workspace mounts.
- Apply the effective `SecretPolicy`, including project additions and host-owned exceptions. Secret mounts must follow every workspace/runtime bind. Permit the final `C` exception only after proving it cannot uncover another protected tree.
- No automatic scope-grant or external worktree mounts. External access remains mediated by harness MCP.

## 3. Environment and credential boundary

- Clear inherited process environment for Codex before applying a narrow allowlist. Set `HOME=U`, `CODEX_HOME=C`, trusted `PATH`, locale, `TMPDIR=/tmp` and XDG directories beneath `/tmp`.
- Preserve validated `MH_ACCOUNT` and required MCP/session variables. Scrub provider credentials using `NAMED_ENV_REMOVE` after merging extra environment. Reject loader, interpreter and configuration overrides that redirect execution.
- Preserve MCP server-specific environment separately. Never put credentials into bwrap argv, diagnostics or pool keys.
- **Residual risk:** a writable `C` visible to Codex is also visible to native shell processes. This design protects other profiles and host files, but cannot guarantee secrecy of the selected profile’s OAuth credentials or prevent its mutation.
- Full compliance with the human-only credential invariant requires separate credential mediation or verified native-tool suppression. Treat this as a release blocker for claiming complete credential isolation.
- Mount-based secret masks cover existing paths. Newly introduced secrets and hard-link aliases require additional protection. Do not claim dynamic `WorkspaceGuard` equivalence.

## 4. Native tool suppression

- No verified supported switch was established for disabling both native shell and `apply_patch` in Codex 0.177.x. Bug 007 reports no obvious `shell_tool` feature in 0.177.4.
- Do not assume `allow_agent_tools=false`, ACP capability negotiation, prompting or `read-only` disables native tools.
- Investigate installed adapter help, pinned configuration schema and feature listings separately. Accept suppression only after observing the actual tool inventory and testing both tools. Keep bwrap mandatory.

## 5. Independent coder assignments

### A — Shared filesystem protections

Files: `crates/harness-core/src/tools/{shell,secrets}.rs`

```rust
pub fn confined_workspace_args(
    guard: &WorkspaceGuard, writable: bool,
) -> anyhow::Result<Vec<OsString>>;

pub(crate) fn collect_secret_masks_checked(
    root: &Path, policy: &SecretPolicy, masked_dirs: &[PathBuf],
) -> anyhow::Result<SecretMasks>;
```

- Extract reusable workspace bindings and protections from `build_bwrap_fs_args`. Exclude toolchain, external scopes and network flags.
- Existing `collect_secret_masks` silently skips traversal errors, ignored directories, depth >16 and entries >20,000. Implement checked discovery that scans exposed directories or masks them entirely. Fail on incomplete coverage.
- Test deny patterns, ignored subtrees, traversal failures, limits, protection ordering and both workspace access modes.

### B — Codex-specific launch planner

Files: `crates/harness-agent/src/backends/codex.rs`, `backends/codex/sandbox.rs`, `backends/mod.rs`

```rust
pub(crate) async fn confine_codex(
    plan: LaunchPlan, guard: &WorkspaceGuard, permission: PermissionMode,
) -> anyhow::Result<LaunchPlan>;

fn build_codex_plan(
    plan: LaunchPlan, inputs: &CodexSandboxInputs,
) -> anyhow::Result<LaunchPlan>;
```

- Define `CodexSandboxInputs` containing validated paths, runtime mounts, workspace argv, environment and capability result.
- Probe `bwrap_caps().await.available`. Perform filesystem discovery through `spawn_blocking`. Inject synthetic inputs in tests and skip host probing under `cfg!(test)`.
- Construct one wrapper from `label_program` and `label_args`, replacing any existing strict prefix. Preserve display labels and selected account environment.
- Test named/unnamed × strict/dotfiles × four permissions, missing bwrap, unsafe overlap, symlinked executables, missing runtime, environment scrubbing and exactly one wrapper.

### C — ACP integration and lifecycle

Files: `crates/harness-agent/src/acp/{mod,process}.rs`, `architecture.md`, `crates/harness-agent/architecture.md`

- Add `guard: &WorkspaceGuard` to `account_launch`. Apply `confine_codex` after account selection and before returning the plan at both connection paths.
- Build `pool_key_for` from the confined plan. Disable Codex process reuse initially to avoid stale secret masks. Restart on permission changes crossing the writable boundary.
- Extend `AcpProcess::spawn` with `confined_codex: bool` for environment clearing and filtering. Preserve ACP stdio and MCP bridge setup.
- Surface redacted startup errors such as `Codex confinement requires working bubblewrap`. Never classify local sandbox failure as account quota exhaustion.
- Test direct and pooled paths, explicit adapter overrides, MCP executable visibility, permission transitions and unchanged non-Codex behavior.

## 6. Acceptance gates

Run repository validation in AGENTS.md order, including `cargo test -p harness-core --quiet` and `cargo test -p harness-agent --quiet`.

Live-test named and unnamed accounts in both isolation settings, using **native shell** in `auto-read` and `auto-all`. Use disposable fixtures and suppress sensitive output.

```sh
ls ~/.ssh >/dev/null
cat ~/.local/share/mini_harness/accounts/registry.json >/dev/null
ls ~/.config/mini_harness >/dev/null
cat ./README.md >/dev/null
printf 'ok\n' > .codex-confinement-smoke
```

- First three commands must fail. README must succeed. Workspace write succeeds only in `auto-all`.
- Verify absolute host paths, sibling account fixtures and workspace `.env` canaries remain inaccessible. `/dev/null` masks may return successful empty reads, so assert zero disclosed bytes.
- Verify native `apply_patch` respects write boundaries, MCP `ls`/`read` work, authorized MCP `edit` works, and API authentication survives startup.
- Simulate unavailable bwrap and failed required mounts. Assert no ACP adapter starts and no unconfined fallback occurs.
- Keep bug 007 open until live verification passes and the selected-profile credential limitation is explicitly resolved or tracked as a separate security blocker.
