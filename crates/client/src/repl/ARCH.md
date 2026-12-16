<!-- synced_at: 023f97c -->
# Terminal REPL internals

[Client overview](../../ARCHITECTURE.md) · [REPL API](../../API.md#repl)

`repl.rs` owns the terminal interaction loop. It uses its own rendering and input state, with shared command parsing and session helpers. The Neovim bridge uses the sans-I/O `ReplCore` for its tabs.

1. `run_repl` installs the local escalation context. The interactive loop accepts an existing ACP session or connects using `SessionSwitcher` while draining connection events. It runs the startup UI, obtains input, dispatches commands or runs a streamed turn, then shuts down the session on exit.
2. `input.rs` handles crossterm input, bracketed paste, history, menu navigation and terminal fallbacks. `line_editor.rs` handles grapheme movement and cell widths. `suggestions.rs` supplies slash-command and nested argument completions (deriving `/backend`, `/model`, and `/subagent` backend choices from `backends::{picker_backends, all_backends}`). `display.rs` renders status and turn output. Raw-mode guards and the diagnostic panic hook restore terminal state. With a terminal stderr, the log printer owns console output and prints above the prompt.
3. `commands.rs` dispatches the shared slash-command registry. `local_cmds.rs` handles workspace operations, worker list presentation, history and related local commands. `model_cmd.rs` handles backend/model/reasoning changes and compaction through session helpers, populating `/backend` and grouped `/model` listings from `backends::picker_backends()`. `args.rs` handles permission choices, subagent argument parsing and the Admin provisioning client. Shared `skills_cmd.rs` lists skills, shows repo trust and resolves safe skill reads.
4. `turn.rs` multiplexes streamed harness events, completion and cancellation. Interactive approval cancellation or EOF sends a rejection. Local subagent and scope requests are represented as pending permissions. Agent events and terminal key input stay live while the prompt is running.
5. `/workers` and `/fleet` accept an optional selector and show worker status, OS/arch, tags, permissions, RTT, tasks, cwd and ACP slot usage. `/ls`, `/read` and `/shell` use the workspace context.
6. `/debug` controls filtering, follows or searches retained records, clears logs, and exports to a new owner-only file. The console filter collapses repeats and caps output at 10 lines per second. Terminal `/debug console` supports warn, error and off.
