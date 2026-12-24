<!-- synced_at: ed2d2e9 -->
# Workspace tool internals

`tools/mod.rs` owns the core MCP registry, dispatch, workspace resolution, shared
output limits and grant state. [Schemas and Rust contract](../../API.md#tools)

## Resolve and dispatch

1. `workspace_tools!` generates `WorkspaceToolDescriptor` rows, `WorkspaceCommand`
   CLI subcommands, `schemars`-derived MCP schemas and `RemoteSpec`s for all five
   tools (`ls`, `read`, `edit`, `shell`, `search`). `execute_workspace_tool`
   selects the adapter's cached `Registry` and every call runs `Guarded`
   (`prepare`, `classify`, `resolve`, `recheck`) before execution;
   `execute_core_tool` selects `WorkspaceSurface::LocalMcp`. Semantic argument
   checks and non-consuming path checks run in `prepare`; `ls` resolves paths
   without applying the secret deny-list because it lists names only.
2. `WorkspaceGuard` resolves the requested path against a canonical root.
   It checks lexical traversal before canonical resolution and checks scope
   again on the resolved target. For a new write, it canonicalizes the
   existing ancestor and rejects dangling symlinks and parent traversal in
   the missing suffix. Protected state checks apply independently of
   `allow_outside`.
3. Read and edit reject protected secret paths. Search prunes them even when
   ignore matching is disabled. Listing can show names without opening
   contents. Repo-local secret policy can add denials. Host-owned policy
   controls allow exceptions.
4. Listing sorts directories first and caps recursion and entries. The text
   reader rejects binary/unsupported encoding, marks line endings and emits
   a content hash. Edit checks an optional expected hash, applies all edits
   before writing, preserves permissions and newline style where applicable,
   and produces a bounded diff. Search supports ignores, globs and a bounded
   Thompson-NFA matcher.

## Scope state

`ScopeSet` shares grants through internal locks. Registration and insertion
acquire roots before grants so a root cannot be registered while a covering
grant is being inserted. Grants need existing canonical
paths, positive lifetimes and a valid use budget. Root, home, protected Git and
credential paths are excluded. Except for parent-origin grants, a grant cannot
cover a registered workspace root. An attenuated child sees eligible live
parent path grants with the same use budgets. Child insertions never propagate
upward. Scope checks that consume uses and checks for delegation are separate
APIs. Task cleanup and expiry remove grants.

`ScopeSet::set_confined` is one-way and applies to children: it refuses path
grants, turns host Git and Podman off and makes the guard ignore
`allow_outside`.

Effective network, Podman and Git policy in a child is constrained by its
parent. Network and browser grants bind a session and expire monotonically.
Parent revocation changes an epoch so existing descendant grants become
invalid. Browser access also checks the Podman ceiling and spends an action
budget.

## Shell and optional executors

- Shell resolves the cwd, checks policy, then builds a command. bwrap binds
  the workspace and eligible grants, protects Git and skill files and masks
  credentials, runtime sockets and secret paths. A linked Git worktree gets its
  gitdir and common `.git` only if the main repository registered it (the
  worktree entry points back at the workspace and neither side contains the
  other); their hooks and config are read-only. Symlinked `.git/hooks`,
  `.git/config` and skill directories are not mounted. Installed Rust
  toolchains get the mounts they need. Public TLS, loader, font and time-zone
  files under `/etc` are visible, and a systemd-resolved stub `resolv.conf` is
  replaced by the upstream one (`pasta` runs with `--dns none`). HOME points at the
  workspace and XDG state goes to the temporary filesystem. Offline network
  isolation depends on the bwrap probe, and confined user networking uses
  `pasta`.
- A confined guard always sandboxes and fails closed without bwrap. Its view
  binds nothing below the root except the root itself, covers skill
  directories and `.git/hooks` with an empty one, mounts private read-only
  snapshots over `.git/config` and the project secret policy, and applies
  secret masks. The agent can still replace a whole `.git`. The environment is cleared,
  rtk is not applied and `TerminalManager` refuses to start a terminal.
- With bwrap unavailable, ordinary confined shell execution can fall back to
  an explicitly labelled env-only mode with host filesystem access. A
  confined interactive shell, a confined shell with active path grants or a
  confined shell requiring user networking fails closed in that situation.
- With host Git enabled, recognized Git/GitHub CLI steps in a simple shell
  chain go through the host-policy checks. The remaining commands use the
  normal shell path. rtk can wrap simple commands when enabled and its binary is visible in the sandbox mounts. Buffered capture uses capped
  head/tail output. Streaming sends without waiting on the consumer, reports
  dropped bytes as gaps and supports cancellation. `TerminalManager` keeps
  bounded output and exposes wait, kill and release.
- `container` constructs fixed rootless Podman arguments with validated image,
  argv, environment, limits and mounts. A network request also needs an
  effective network allowance. `browser` has its own session and isolated
  driver, with outbound access routed through the web module.
  [Web internals](web/ARCH.md)
- `toolset` resolves named presets and groups. The core registry is the five
  local tools. Agent-side opt-ins, including Telegram, use the shared names
  and presets but have their own registration and dispatch.
