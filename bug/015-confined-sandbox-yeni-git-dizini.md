# 015 — A confined agent can replace `.git` or `.mini_harness` with its own

- **Found:** 2026-12-22, documentation review. Narrowed the same day: in-place changes are now blocked.
- **Severity:** low. The command still cannot leave its directory.

## Issue

The confined sandbox (`confined_protection_args`, `crates/harness-core/src/tools/shell.rs`) mounts read-only copies over an existing `.git/config`, `.git/hooks` and `.mini_harness/secrets.json`. The agent can still rename the parent directory and create a new one, with its own hooks and config or without the project's extra `deny` patterns. Mounts cannot prevent that. The ordinary sandbox has the same limit.

It matters only if git later runs in that directory outside the sandbox. The harness's own git runs were reviewed: the server and worker ones do not use a confined project's repository config or hooks. A person running git, `/diff` or `docs check` there would.

## Acceptance criteria

- A decision: accept the limit and document it, or detect a replaced `.git` / `.mini_harness` after a confined command and warn or refuse.
- If accepted, `/diff` (`crates/client/src/nvim_bridge/slash.rs`) also ignores clean filters from the repository's config.
