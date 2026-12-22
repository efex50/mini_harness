# 017 — Legacy `harness/tool_call` shell can see protected worker paths outside its `cwd`

- **Found:** 2026-12-22, documentation review; from reading the code, not reproduced.
- **Severity:** low/medium. Older than the pre-approval change; needs a worker rooted above its own state, such as `$HOME`.

## Issue

`validate_legacy_shell_args` (`crates/worker/src/fleet/worker/exec.rs`) refuses a `cwd` that overlaps a protected path, but the sandbox still binds the whole worker root. A command started in an allowed directory can therefore name a protected file by path. Only the account and Telegram data directories and the files on the secret deny list are masked. The scoped call (`scoped_tool.rs`) narrows the sandbox root to `cwd` and is not affected.

## Acceptance criteria

- The legacy shell narrows its sandbox root like the scoped call, or masks every protected path.
- A test through the real shell path that reads a protected file by absolute path from an allowed `cwd` and fails.
