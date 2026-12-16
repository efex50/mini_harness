<!-- synced_at: 266f93a -->
# S8 backend catalog

A registration table in `harness-agent/src/backends/` binds each built-in
`BackendPreset` to a `BackendProvider`. Descriptors refer to providers for
identifiers, aliases, labels, models and reasoning levels. They express
eligibility, ordering and the link to the existing account family resolver.
`Custom` requires a command and has no provider. Preserve serde and clap
spellings, including the difference between root `opencode` and the derived
preset's `open-code`. Check collisions, round trips and ordering in tests.

General lookup trims and folds ASCII case. Role normalization runs separately
and maps Gemini to AGY and ClaudeAdapter to Claude. A candidate can also
use the ChatGPT family name. Settings, session caps, CLI and Telegram retain
their narrower input grammars. Role model preferences and suffix parsing are
selection policy. Live ACP data still takes priority over provider defaults.

| Consumer | Order |
| --- | --- |
| Registration and root CLI | agy, gemini, claude, claude-adapter, opencode, codex (CLI adds custom) |
| REPL, admin and dry run | agy, claude, codex |
| Neovim picker, worker probe and primary roles | agy, claude, opencode, codex |
| Settings after auto, non-fast automatic roles | claude, agy, opencode, codex |

Neovim reads enum options from the existing `settings/get` schema and model
groups from bridge picker messages. Pre-response Lua needs only an automatic
choice. Never send launch data or credentials. Telegram keeps
`define_commands!`; role choices use the shared candidate parser and account
commands select eligible families while preserving local-only device login.
There is no independent Telegram model picker in this tree.
