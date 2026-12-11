# `bug/` — Active Bug Queue for CLI Agents

This directory accumulates detailed, self-contained bug reports when the Main Agent / middle manager cannot fix an issue autonomously.

## Workflow Rules
1. **Pick a bug file** (`001-*.md`, `002-*.md`, etc.) and check `git status` / `git diff` first so no in-progress edits from previous runs are lost.
2. **Consult `agy` / Opus on architectural & design decisions** before implementing significant changes (user requirement).
3. **Design for autonomous background operation**: `mini_harness` is designed to run unattended in the background. Prefer attribution/audit logs, clean recovery, and non-blocking defaults over unnecessary human approval gates.
4. **Verify**: Run `cargo test` (and check build/clippy as appropriate).
5. **Clean up when done**: Once a bug is fixed, verified (`cargo test` passing), and committed, **delete its `bug/NNN-*.md` file** (and mark the corresponding `bug_report` ID resolved if applicable). During multi-lane orchestration, the outer orchestrator deletes the file after full verification.

## Filing New Bugs
When a Main Agent, middle manager, or CLI agent encounters an unfixable or deferred bug, record it as a self-contained `bug/NNN-<short-slug>.md` file containing:
- Observed issue / reproduction context
- Affected files / components
- Acceptance criteria

This lets a CLI agent pick up and resolve the bug autonomously.
