<!-- synced_at: 8712929 -->
# S12 infrastructure primitives

Share byte persistence and wire construction. Each caller keeps its own policy, including failures.

See the [write inventory](s12-private-writes.md) for original locations and sequences.

## Write sequence

In `harness_core::private_file`, expose `create_private_dir_all(&Path) -> io::Result<()>` and
`write_private_atomic(path: &Path, tmp: &Path, bytes: &[u8], mode: RenameMode) -> Result<(), (WriteStage, io::Error)>`.
Callers supply a sibling temp path and prepare the parent. Open exclusively at 0600 on Unix, write all,
sync, then rename. Use the platform defaults on non-Unix. Preserve the original I/O error and attach
caller-specific context by stage. The caller owns cleanup, including any stale-name handling.
The fixed fleet temp assumes serialized saves to the same destination. Other stores retain their
best-effort temp removal even on open errors. An exclusive-open collision can therefore still
trigger removal by the caller. Changing collision recovery needs its own compatibility review.
Unix recursive creation requests 0700 from the start. This tightens **new** directories compared with
umask-dependent mkdir in the old stores. Never chmod an existing shared directory.

Migrate in this order (locations at the base revision).

1. Server `fleet/store_util.rs:35` keeps optional paths, compact JSON, stale .tmp removal,
   rename with file open and no failure cleanup. For a target already ending in .tmp, use a
   random sibling to avoid unlinking the destination. The core writer rejects missing filenames or
   non-sibling temporary paths at open with InvalidInput. Previously these could fail later in the OS.
2. Agent `settings/schema.rs:1130` keeps pretty JSON with newline, PID/counter temp and open rename.
   Server `server_settings.rs:508` closes first, preserving the standalone create-only API.
3. Server `fleet/tokens/persist.rs:65` retains parent fallback, counter, close before rename and diagnostics.
4. Server `update/pending.rs:145` requires a parent, random temp, explicit Unix O_NOFOLLOW and
   mandatory directory sync after rename. Failure there may mean the new file is already visible.

Keep agent `settings.rs:1337` separate. It copies existing permissions, flushes and falls back to a direct
write. Worker `update.rs:200` truncates a reusable temp and adds a newline. Both need separate decisions
on failure and permission changes. Role candidates chmod existing parents. Identity, policy, runbooks,
snapshots and client state need their own lifecycle review. Append logs, lock files, DB files, staged
binaries and streamed uploads have different ownership or durability requirements.

## Other boundaries

- Move `resolve_app_dir(Option<&OsStr>, Option<&OsStr>, Option<&OsStr>, &[&str]) -> PathBuf` to
  core paths for agent settings, REPL history, tokens and identity. Ignore blank inputs, retain original
  nonblank bytes, allow relative XDG and fall back to .mini_harness. Protected roots keep absolute XDG
  and optional resolution. History databases and diagnostics have distinct platform fallbacks.
- Telegram poller shares `next_delay(&mut u64) -> Duration` for the independent 1 s and 2 s sequences
  capped at 60 s. Keep 429 Retry-After, worker jitter and webhook scheduling separate.
- Core RPC builds JSON values for success/error and notification envelopes. The MCP proxy uses
  `BridgeToolCall` for `harness/tool_call` and the Admin bridge shares the method name.
  Keep arbitrary IDs, unknown methods and each decoder's missing-field, version and framing policy
  local. MCP ignores null IDs while the Admin bridge echoes an explicit null.
- Server TLS lists the eight existing re-exports. Core aliases name the underlying Tokio Rustls
  builder handles. Changing their representation would break callers and is deferred.
  The client uses `ChannelEscalator::with_receiver()` with opaque receiver and reply handles.
  Keep `new()` for raw-channel compatibility. Defer generic store and redaction wrappers.

## Verification

Exercise initial permissions, nested and existing parents, replacement, collisions, failures, and
pending consumption. Compare whitespace, relative and missing path inputs and non-UTF-8 Unix paths.
Check capped delay sequences and RPC fixtures including null IDs and unsupported methods.
The host runs formatting, workspace all-target checks, standalone worker without defaults and worker-lite,
affected tests and docs check. Inspect Unix and non-Unix branches independently.
