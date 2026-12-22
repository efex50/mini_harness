<!-- synced_at: ed2d2e9 -->
# Fleet internals

`proto.rs` owns the versioned wire types, capability flags, error codes and
limits. [Wire and Rust contract](../../API.md#fleetproto)

## Connection flow

1. A worker or controller sends a typed hello line. The receiving daemon parses
   `FirstLine` to choose the hello type and checks the protocol version.
2. Worker authentication can use legacy tokens, activation, an existing
   Ed25519 key, key rotation or TLS-only pairing. Challenge responses prove
   key possession. `identity` signs or verifies a domain-separated transcript
   binding worker ID, challenge and nonce. Rotation also binds the replacement
   public key. Pairing uses a dedicated transcript ID, then pending/wait
   messages while the server handles human approval. Token storage, approval
   and decision state belong to the server.
3. A successful `Welcome` is followed by JSON-RPC over capped NDJSON.
   `WorkerCaps` gates optional calls and task fields (including `scoped_tool_call`
   for `harness/tool_preflight_v1` and `harness/tool_call_v1` via
   `ScopedToolCallParams`; `task_steer` for `fleet/steer`; `pre_approved_exec`
   for the `pre_approved` flag on tool calls, sent for Main Agent shell calls in
   `auto-all` or `full-auto` mode). Exec and PTY output, approvals, tunnels, files,
   sessions, lifecycle, Telegram, knowledge and bug-report relays use the shared contracts. `BUG_REPORT_CALL`
   carries only a raw title and detail (plus an informational role); the
   server derives the project from the task ticket, which `Debug` hides.
   `RunTaskParams.confined` requires `WorkerCaps.confined`. Desktop tunnel ports trigger consent on
   the worker. Health travels back with heartbeat replies.

## Identity and diagnostics

- A credential file is local, versioned and saved atomically with mode 0600 on
  Unix. Loading checks private permissions and compares the stored public key
  with the key derived from its PKCS#8 value in constant time. The default
  path delegates to `paths::resolve_app_dir`: `MINI_HARNESS_CONFIG_DIR`,
  `XDG_CONFIG_HOME/mini_harness`, `HOME/.config/mini_harness`, then
  `./.mini_harness` (retaining relative XDG and non-UTF-8 inputs).
- Registered IDs combine sanitized worker and host labels with a CSPRNG
  suffix. Selectors support literal IDs, `all`, tags and comma-separated
  unions. Upload IDs and session IDs have their own validators.
- `health` samples Linux proc files and disk capacity on Unix. Missing
  measurements are optional. `hints` adds idempotent next-step messages.
  `redact` removes private key blocks, sensitive key/value forms, bearer
  tokens, known token prefixes and Telegram bot tokens from diagnostic text.
- A line over its byte cap is connection-fatal. Tunnel data is base64 and must
  decode to a nonempty chunk within the protocol cap. Shell and tunnel credit,
  replay, message and lifetime bounds are declared alongside their payloads.
