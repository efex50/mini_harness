# 016 — `files/write` with `subdir` breaks on a worker with `--policy-file`

- **Found:** 2026-12-22, documentation review; from reading the code, not reproduced.
- **Severity:** low. The efeserver worker does not use `--policy-file`.

## Issue

`gate_path` (`crates/worker/src/fleet/worker/policy_gate.rs`) resolves `path` against the worker root and replaces it with an absolute path. `handle_files_write` (`files.rs`) then applies it to a guard rooted at `subdir`. A path relative to the subdir is therefore refused, or resolved to a different place than the caller meant. It does not bypass `[paths]`: the checked path is the written path.

Affected callers: project uploads from `main_agent/workflow.rs` and `telegram/project_route.rs`.

## Acceptance criteria

- The gate resolves `path` below `subdir` when it is set, with the same `[paths]` checks on the final path.
- A test with a policy, a `subdir` and an allowed path, plus a denied one.
