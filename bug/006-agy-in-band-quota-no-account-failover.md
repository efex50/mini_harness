# BUG-006: `agy` in-band quota failover — remaining gaps

- **Severity:** Medium (core fix landed 2026-12-12; follow-ups below)
- **Component:** `crates/client` one-shot runner, `crates/harness-agent/src/accounts/*`
- **Project:** `mini-harness` (`/home/efe/projeler/mini_harness`)

## Already Fixed (2026-12-12)
- agy in-band warnings (incl. "Individual quota reached ... Resets in 2h9m7s") are detected, the account gets a persisted cooldown until the parsed reset time, and `AcpSession::prompt` returns `InBandQuotaError`.
- The router skips cooled-down / 0%-quota accounts in every strategy (while a healthy one exists); unpinned resumes move off an exhausted account with history replay.
- One-shot `-p` exits with code **75** on an in-band quota error.

## Remaining
1. **Retry within the same `-p` run:** `crates/client::run_oneshot` should retry the turn on the next eligible account instead of exiting 75.
2. **Live check:** confirm agy `session/load` fails for a session id from another account home so the history-replay fallback triggers (assumption, unverified live).
3. **`failover` strategy uses a possibly stale `quota.json`** (skip of 0% accounts only works while the cache is < 30 min old); consider a cheap refresh before selection.
4. `-r <agy-session> --backend claude` still fails with "session is bound to account ... not a claude account" (cross-backend replay of a bound session).

## Acceptance Criteria
- Unit tests for (1) and (3); `cargo test -p harness-agent -p client` passes.
- **Delete this file once fixed and verified.**
