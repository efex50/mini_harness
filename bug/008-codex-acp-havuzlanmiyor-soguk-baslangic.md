# 008 — Codex ACP processes are never pooled (cold start on every session)

- **Filed:** 2026-12-15 (user request)
- **Severity:** performance / UX (not a security bug — the current behaviour is the *safe* one)
- **Related:** bug 007 (`007-codex-yerel-shell-tum-diski-okuyabiliyor.md`, mandatory bwrap confinement, commit `b2dd852`), `todo/fikir/luna-judge-katmani.md` (judge latency budget), `todo/açık/repo-omurga-redesign.md` S11 (account family contract; Codex confinement + pool tests must stay green)

## Observed issue
Every Codex ACP session (`--backend codex`, ChatGPT accounts, `gpt-6-luna` / `gpt-6.2-sol` / `gpt-6.3-astra`) spawns a fresh bubblewrap-confined `codex-acp` process. Other backends (agy, claude, opencode) reuse warm pooled processes up to `session_cap`. Consequences:
- slow startup for every codex subagent / role call;
- the planned luna judge cannot meet its 1.5–3 s budget (Neon's consultation finding);
- parallel codex subagents multiply process + sandbox setup cost.

## Cause (intentional)
`crates/harness-agent/src/acp/mod.rs`:
- `confines_codex()` — Codex launches are always bwrap-confined (bug 007).
- `pool_reuse_allowed(backend)` returns `false` for Codex: the secret masks and the workspace bind (read-only for `auto-read`/`plan` vs writable for `auto-all`) are fixed at launch, so sharing a warm process could serve a stale mask set or the wrong writable boundary (e.g. a read-only subagent getting an `auto-all` writable process).

## Proposed fix: keyed pool
Allow reuse only when the confinement is provably identical. Pool key:
`(backend, account id, workspace root (canonical), write mode (ro/rw), mask-set hash (secret denylist + project `.mini_harness/secrets.json` + account-root masks), extra binds hash, CODEX_HOME)`.
- Different key → new process (today's behaviour).
- Mask/policy file change → key changes → old processes drain and are not reused (or are proactively retired).
- Account lease / quota routing keeps working per key (one lease per process).
- A fixed judge profile (tool-less, plan mode, empty temp cwd, read-only bind) gives one warm judge process per account.

## Acceptance criteria
- [ ] Two codex sessions with the same key reuse one process (up to `session_cap`); measured startup improvement recorded.
- [ ] Tests: different write mode / workspace / account / mask set / CODEX_HOME never share a process; editing `secret_policy.json` or `.mini_harness/secrets.json` retires reuse for the old key; a read-only session never receives a writable process.
- [ ] Bug 007 tests and confinement fail-closed behaviour stay green (confinement failure never falls back to unconfined).
- [ ] Security review (Opus/Astra) of the key definition before merge.
- [ ] Docs: `crates/harness-agent/src/acp/ARCH.md`, AGENTS.md codex gotcha.
