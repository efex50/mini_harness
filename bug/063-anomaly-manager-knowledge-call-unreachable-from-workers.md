# [ANOMALY] `MainAgentHub::manager_knowledge_call` is only called from tests — Middle Managers cannot reach the knowledge base

- **Type:** anomaly (dead code path / missing bridge)
- **Found:** 2026-12-12, during the module-card design (docs/research/modul-karti-sub-manager-tasarimi.md §0); verified with grep

## Observed

`crates/server/src/main_agent/tools.rs:1199` defines `pub async fn manager_knowledge_call(...)`. Its doc comment says it serves a project's Middle Manager: it scopes the call to the project and records server-derived `AuthorRole::Manager` attribution. However, every call site is inside `#[cfg(test)] mod tests` (lines 2591, 2613, 2629, 2643). No fleet RPC, worker tool or handoff path invokes it, so a Middle Manager running on a worker has no way to read or write the project wiki.

Related limit: `knowledge(action="refresh")` (~`tools.rs:1526`) only works when the project root is on the server's local disk. For remote workers it fails with `project root ... is not accessible locally`.

## Affected

- `crates/server/src/main_agent/tools.rs` (`manager_knowledge_call`, `knowledge` refresh)
- `crates/harness-core/src/fleet/proto.rs` / `crates/server/src/fleet/server/connection.rs` (no worker→server knowledge RPC)

## Acceptance criteria

- Either wire a worker→server RPC (server derives `project_id` from the task, never from the model) that routes Middle Manager `knowledge` calls through `manager_knowledge_call`, or delete the function and update the docs.
- `refresh` supports remote workers, e.g. via the existing `files/list` + `files/read` RPCs, or documents the limitation.
- Tests for project-id isolation: a worker cannot target another project.
