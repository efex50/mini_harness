<!-- synced_at: 9f6d83a -->
# Telegram bridge internals

[Server architecture](../../ARCHITECTURE.md) · [Telegram API](API.md#telegram)

## Inbound routing and roles

`TelegramHub` supports polling (`poller.rs` shares `next_delay` doubling up to 60 s across independent 1 s error and 2 s 409 Conflict backoff sequences, keeping 429 `retry_after` separate) and webhook ingestion. Both normalize input and resolve the principal before command or conversation dispatch. Unauthorized chats and users are ignored and audited as `tg.denied`. The allowed target and role come from the bridge configuration and ACL store. Notify-role chats receive notification text without interactive approval buttons.

`commands.rs` defines the built-in menu (via `define_commands!`, `CommandKind`, `ALL_SPECS`). `dispatch.rs` owns command routing and delegates account health/routing (`accounts.rs`, using `harness_agent::backends::selection::{remote_account_families, telegram_account_family}` for `/accounts add` usage and local-device-login errors), role candidate management (`/role` in `role_cmd.rs`, private Admin DM with 60s step-up), harness settings (`/settings` in `settings_cmd.rs`), bugs, update, yolo, ACL, projects and project policy operations. ACL commands include `/channel_token`, `/auth`, `/chats`, `/revoke_chat`, `/allow_user`, `/revoke_user` and `/users`. Operations include status, worker/task queries, approvals, cancel, modes, execution and questions. Queue controls route to the Main Agent (or busy chat session) inbox: `/steer <text>` queues a `Steer` item for mid-turn injection, `/steer! <text>` (also `/interrupt <text>`, parsed from raw text because Telegram command names cannot contain `!`) cancels the running turn and processes the message next, and `/queue [list | clear | drop <id>]` inspects or edits the queue. Busy prompts enqueue instead of rejecting and auto-drain at turn end; Notify-role chats are silently denied queue/steer writes (`tg.denied` audit). Configured chat targets route private Admin turns or project conversations. The operator's Telegram private DM and step-up protect sensitive Admin actions.

`/settings [list|show]`, `/settings <key>`, `/settings [set] <key> <value>` and `/settings reset <key>` are restricted to private Admin DMs (`chat_id > 0 && chat_id == user_id`, level Admin). Keys, labels, help, defaults, options, validation, reset semantics and `applies` (`live`, `next_session`, `restart`) come only from `harness_agent::settings` descriptors filtered by `SettingSurface::Telegram` (the `SETTINGS_DESCRIPTORS` schema), so the command holds no key table. Reads render sections from the on-disk `settings.json` with secrets redacted and HTML-escaped. Mutations post a 60s `[Confirm] [Abort]` card (`PendingAction::HarnessSetting { key, value_json }`; `value_json: None` means reset), re-check the private Admin DM on confirm, write through `patch_json_setting_in_file` and audit `tg.settings` (denials too).

## Approvals and project replies

`/mode main` changes the Main Agent mode. Enabling `full-auto` is a private Admin step-up flow. `/mode <project_id> <ask|auto-read|plan|auto-all> [ttl]` changes project mode with a 30-day TTL cap. The private Admin `/project` commands list or change `net`, `podman`, `git`, `timeout`, `allow-outside-workspace` and `allow-all` policy, audited as `tg.project.policy`. Project AutoAll keeps the provisioning and account-directory boundaries and secret redaction.

Worker approval cards are assembled from the current fleet approval and project task data. They show the relevant project, worker, tool and reason in addition to redacted operator notes. Text is redacted before HTML escaping. Interaction state tracks callbacks, expiry and externally resolved approvals. Middle Manager replies use a server-derived single-project opaque origin that binds the target chat. Agents do not choose the destination, and delegated subagents do not inherit the reply capability.

## Media and outbound rendering

Bounded downloads land in a private swept `telegram_media/` directory. Sniffed content becomes inert `<data>` text or ACP content blocks. The optional `[media_reader]` vision backend handles input the Main Agent cannot read. Session association, rate limits and bounded rendering protect the Bot API boundary. `ToolGroup::Telegram` is opt-in through an explicit `@telegram` tool spec.
