<!-- synced_at: 8712929 -->
# S12 private write inventory

Locations refer to the original Rust sources under each crate's `src/`. The scan excludes account
directories, credential data and test fixtures. Sequences below describe existing writes, including
pre-existing exceptions to the desired permission and durability rules. “Exclusive” means create-new
at 0600 on Unix. “Sync” means file sync unless a directory is named.

## Selected stores

| Site | Existing sequence |
|---|---|
| server/fleet/store_util.rs:36 | No path skips serialization. Compact JSON → mkdir → remove stale fixed temp → exclusive → write → sync → rename open. Leaves temp on failure. |
| harness-agent/settings/schema.rs:1130 | Pretty JSON + LF → mkdir → exclusive PID/counter temp → write → sync → rename open → remove temp on error. |
| server/server_settings.rs:508,531 | mkdir → PID/counter name → pretty JSON + LF → exclusive → write → sync → close → rename → remove temp on error. Startup also calls the create-only function directly. |
| server/fleet/tokens/persist.rs:21,65 | Sort → DB branch or versioned pretty JSON + LF → mkdir → exclusive PID/counter temp → write → sync → close → rename → remove temp on error. |
| server/update/pending.rs:145 | Require parent → mkdir → random exclusive no-follow temp → write → sync → rename open → directory sync → remove temp on error. Also used by update/apply.rs:125,312. |

## Other replacements

| Site | Existing sequence |
|---|---|
| harness-agent/settings.rs:1337 | mkdir → inspect destination → exclusive → copy old permissions if present → write → flush → close → rename. On failure remove temp and write directly. |
| harness-agent/settings/role_candidates.rs:335 | mkdir → best-effort chmod 0700 → normalize → pretty JSON + LF → exclusive → write → sync → close → rename, with failure cleanup. |
| harness-core/fleet/identity.rs:255, server/fleet/runbooks.rs:598 | Exclusive → write → sync → close → rename, with caller-specific errors and cleanup. |
| harness-core/policy.rs:795 | Exclusive → write → sync → rename → best-effort directory sync. |
| server/main_agent/store.rs:107 | Private directory and symlink check → remove stale temp → exclusive → write → sync → rename open. |
| server/telegram/acl.rs:970 | Directory mode 0700 → exclusive no-follow → write → sync → rename → directory sync. |
| harness-core/inbox.rs:435 | mkdir → pretty JSON → write fixed temp → best-effort chmod 0600 → rename. No sync. |
| harness-core/kvkk.rs:129,152,216 | Open private and tighten mode → append. Prune truncates private temp → write → sync → rename. |
| harness-agent/fleet/profiles.rs:103,120 and worker/fleet/worker/managed.rs:125,146 | mkdir and tighten → truncate temp → chmod 0600 → JSON + LF → sync → close → rename. |
| worker/fleet/worker/state.rs:253 and worker/update.rs:215 | Create or truncate with 0600 creation mode → JSON + LF → sync → close → rename. Existing temp permissions may differ. |
| harness-agent/agy_store/ledger.rs:408,510,522 | No-follow private append and flush. Compaction uses exclusive no-follow temp → records + LF → sync → rename. |
| client/design.rs:445, client/nvim_bridge/{admin.rs:259,helpers.rs:327,settings.rs:101}, client/nvim_launcher.rs:242 | Exclusive temp → write → sync → rename. Runtime extraction separately syncs directories at launcher line 278. |
| server/fleet/inventory.rs:752 | File::create → write → sync → close → rename. No explicit private mode. |
| server/db/migrations.rs:325 | Private staging directory → SQLite snapshot → chmod → sync → rename → chmod → parent sync. |

## Other lifecycles

- Logs use append or rotation. See server/fleet/{audit.rs:624–666,task_history.rs:532–591}
  (write, flush, rotate, reopen at 0600), harness-core/lease.rs:355, harness-diag/stdio_guard.rs:69
  and client/diag.rs:139 (private no-follow append, tighten permissions). repl-core/record.rs:45
  starts an exclusive no-follow recording and flushes events.
- Locks use an open handle. See repl-core/lock.rs:151, server/telegram/state.rs:139,
  server/update/apply.rs:375 and harness-agent/agy_store/ledger.rs:557. Broker sockets use
  a private directory and socket chmod in harness-agent/tools/subagent_broker/server.rs:26,116.
- Database creation uses exclusive no-follow then SQLite ownership in server/{db.rs:300,
  knowledge/store.rs:2094,bugs/store.rs:957}. The common DB path checks and tightens mode at :345.
- Client exports use exclusive creation and streaming in debug_cmd.rs:452, log_forwarder.rs:293
  and nvim_bridge/helpers.rs:573. nvim_launcher.rs:324 writes and syncs an ephemeral auth file,
  while :733 truncates and tightens a diagnostic file. Server telegram/media.rs:339,571 creates
  private scratch files and writes media. Agent agy_store/gc.rs:842 exclusively creates a no-follow lock, writes PID and time, then syncs.
- Transfers use multiple operations. See worker/fleet/worker/files.rs:674 (exclusive, chunks, sync,
  requested mode, rename) and server/remote.rs:2054 (truncate, append chunks, sync, rename).
  Client session.rs:1496 and harness-agent/fleet/ctl/files.rs:303 publish downloads with separate
  collision rules. Core tools/edit.rs:138 inherits destination mode, writes, flushes, syncs and renames.
- Server update/apply.rs:745,819,832 exclusively stages, copies or writes and syncs artifacts.
  update/swap.rs:44–69 changes executable mode, syncs, backs up and swaps. Worker update.rs:129
  stages an executable. Service definitions in worker/platform/{linux.rs:53,macos.rs:117} use 0644.
- Server tls.rs:79 writes the private key before chmod. Worker install.rs:224 truncates, sets
  mode, writes and flushes. These and the inbox path warrant separate permission review.
