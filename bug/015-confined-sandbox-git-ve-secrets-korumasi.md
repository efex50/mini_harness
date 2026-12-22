# 015 — Confined sandbox leaves `.git/hooks`, `.git/config` and `secrets.json` writable

- **Found:** 2026-12-22, documentation review; confirmed by reading the code, not reproduced.
- **Severity:** low/medium. The command still cannot leave its directory.

## Issue

`build_confined_bwrap_fs_args` (`crates/harness-core/src/tools/shell.rs`) binds the workspace read-write and protects only the skill directories. The ordinary view (`build_bwrap_fs_args`) also binds `.git/hooks`, `.git/config` and `.mini_harness/secrets.json` read-only, as AGENTS.md §3 requires. The `edit` tool refuses these paths in both cases.

- A confined agent can plant a git hook or config that runs if someone later runs git in that directory outside the sandbox.
- It can remove a project's extra `deny` patterns. The built-in deny list still applies.

## Why the obvious fix is wrong

Copying the ordinary binds adds bind sources *below* the workspace. The function avoids that on purpose: a concurrent confined process could swap the source for a symlink and expose a host file. The agent can also create a fresh `.git` when none exists.

## Acceptance criteria

- Existing `secrets.json`, `.git/hooks` and `.git/config` cannot be changed from a confined shell, without a bind source inside the workspace (for example a private snapshot read with `O_NOFOLLOW`).
- A decision for a `.git` the agent creates itself: refuse it, or guarantee that no host git runs hooks or config from confined directories.
- Tests in the real `run_shell` path, including a symlink swap.
