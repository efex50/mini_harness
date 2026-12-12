# [ANOMALY] AGENTS.md lists an `mrepo:` skill tier that does not exist in code

- **Type:** anomaly (doc-vs-code mismatch)
- **Found:** 2026-12-12; verified with grep (no `mrepo` anywhere under `crates/` or `src/`)

## Observed

`AGENTS.md:89` says skill trust is derived from location with prefixes `main:`/`project:`/`mrepo:`/`user:`/`repo:`. The `SkillTier` enum (`crates/harness-agent/src/skills/mod.rs` ~27-32) has only `Main`, `Project`, `User`, `Repo`. Agents reading AGENTS.md may assume a fifth tier with its own trust rules.

## Affected

- `AGENTS.md` §3.3
- `crates/harness-agent/src/skills/{mod.rs,discover.rs}`

## Acceptance criteria

- AGENTS.md lists exactly the tiers in `SkillTier`, or the missing tier is implemented and tested.
