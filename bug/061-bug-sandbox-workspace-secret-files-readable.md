# [BUG] Secret files inside the workspace (e.g. `.env` with TG_BOT_TOKEN) are readable by sandboxed agents

- **Type:** bug (security hardening)
- **Found:** 2026-12-12 (live check with `mini_harness tool shell` on efeserver)

## Observed

```
$ mini_harness tool --cwd . shell 'cat .env | cut -c1-12'
TG_BOT_TOKEN
TG_CHAT_ID=9
```

The repository root contains `.env` with the Telegram bot token and chat id. The bwrap sandbox binds the whole workspace read-write (`--bind <root> <root>`, `crates/harness-core/src/tools/shell.rs` ~line 1118) and the `read`/`search` MCP tools (`crates/harness-core/src/tools/read.rs`, `search.rs`) also read it. Any agent working in the repo — including one steered by prompt injection while the Main Agent is in `full-auto` (no human approval) — can read and exfiltrate these secrets. AGENTS.md §3.1 says `TG_BOT_TOKEN` must never reach stdout/logs; nothing prevents an agent from printing it.

## Affected

- `crates/harness-core/src/tools/shell.rs` (bwrap binds), `read.rs`, `search.rs`, `ls.rs`, `ignore.rs` (WorkspaceGuard / ignore rules)
- `crates/harness-core/src/fleet/redact.rs` (outbound redaction is the only current safety net)

## Acceptance criteria

- A deny-list of secret file patterns inside the workspace (at least `.env`, `.env.*`, `*.pem`, `*.key`, `.credentials.json`, `serve.toml`, `admin.token`, `ctl.token`, `tg_bot.token`, `**/accounts/**`) is masked in bwrap (`--ro-bind /dev/null <file>` or tmpfs) and refused by `read`/`search`/`edit` with a clear "secret file" error; configurable per project.
- `ls` may show the name but never the content.
- Tests for each tool path; AGENTS.md §3 updated.
