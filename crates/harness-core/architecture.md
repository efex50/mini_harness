# harness-core Architecture

> Scope: this document is derived only from crates/harness-core/Cargo.toml, every file under
> crates/harness-core/src/, and crates/harness-core/tests/. It describes the crate as it is,
> not an intended future design.

## 1. Purpose & Role in Workspace

harness-core is the shared library layer for the mini-harness workspace. Its Cargo description
is explicit: "Core protocol, TLS, permission and workspace tools (no ACP/PTY/TUI/HTTP)".
It is consumed by harness-agent, harness-diag, repl-core, worker, worker-lite, server, client,
and the root mini_harness binary (workspace dependencies in Cargo.toml).

It supplies the pieces that must behave identically on both sides of a connection:

- Fleet wire types, capability flags, selectors, limits, and validation helpers.
- JSON-RPC 2.0 over newline-delimited JSON, including bidirectional requests and notifications.
- TLS server/client setup over rustls, with an optional plain-TCP path.
- Ed25519 worker identity, challenge-response transcripts, credential-file persistence.
- Worker-local policy parsing/enforcement, named actions, signed policy envelopes.
- In-memory task leases and the hash-chained local audit log.
- KVKK transparency policy and the employee-viewable access log.
- Signed binary update manifests.
- PROXY protocol v1/v2 handling for trusted upstream proxies.
- Workspace-confined file tools (ls, read, edit, search, shell), including sandboxing.
- Scope grants (`ScopeSet`): time-boxed, validated permissions to reach paths outside a workspace root.
- Tool presets (`Toolset`, `ToolGroup`), including the opt-in `telegram` group.
- A minimal HTTP/1.1 client (`httpc`) over rustls; callers supply socket addresses and redirects are never followed.
- Telemetry/privacy helpers: health metrics, secret redaction (including Telegram bot URLs), detailed inventory.
- The asciinema v2 (.cast) format: types, bounded reader and size-capped writer.
- The console-ownership flag that lets a frontend suppress raw stderr diagnostics.

It is a library, not a daemon. Listener loops, ACP sessions, HTTP admin APIs, PTY transport,
and TUI/presentation live in the other crates. Its direct effects are local filesystem state
(identity, policy, audit/access logs), process execution, /proc and statvfs reads, and TCP/TLS
streams handed to callers.

## 2. Dependencies & Isolation Boundaries

Workspace-inherited dependencies:

| Dependency | Role in this crate |
|---|---|
| anyhow | Error propagation and contextual errors. |
| clap | PermissionMode derives ValueEnum for CLI parsing. |
| ring | Ed25519 sign/verify, SHA-256, CSPRNG. |
| rustls, rustls-pemfile, tokio-rustls | TLS 1.2/1.3 server and client configuration and streams. |
| webpki-roots | Default client root store when no custom CA is supplied. |
| serde, serde_json | All wire, policy, credential, audit and inventory formats. |
| tokio | Async RPC, TLS, process I/O, timers, channels, file streaming. |
| tracing | Logging facade only; rpc.rs emits events under target mh::rpc. No subscriber is installed here. |
| libc (Unix only) | statvfs, kill process groups, O_NOFOLLOW. |
| tempfile (dev only) | Filesystem-backed tests. |

Isolation boundaries are deliberate:

- There is no tracing-subscriber dependency: collecting and rendering events is left to callers.
- There are no ACP, PTY, TUI, HTTP-framework, or database dependencies. The crate defines
  protocol types and local mechanics; transport ownership stays with callers.
- No global network listener or server state is created here. Process-wide mutable state is
  limited to the tool output-limit set (OnceLock of RwLock of ToolOutputLimits), small atomic
  counters used for temp names/entropy, cached capability probes (bwrap, rtk), and the
  console::OWNED atomic flag.
- Persistent state is caller-supplied paths: worker-identity.json, policy files, policy public
  keys, audit JSONL, and access JSONL. The crate applies permission checks and atomic-write
  rules to those files, but does not choose deployment paths except for the identity default.
- Binary size/feature isolation is reflected in publish = false and the thin dependency list;
  heavy runtime concerns are not pulled into the core library.

## 3. Module Map

### Root modules (src/lib.rs declares all public modules)

| File | Responsibility |
|---|---|
| src/lib.rs | Public module declarations: cast, console, error, fleet, httpc, inventory_detail, kvkk, lease, mcp_ident, net_policy, paths, permission, policy, proxy_proto, rpc, sync, tls, tools, update. |
| src/cast.rs | asciinema v2 (.cast) format: CastHeader, CastEvent/CastEventKind, event-line formatting, resize parsing, Utf8ChunkDecoder, bounded streaming CastReader (CastLimits) and size-capped CastWriter with a truncation marker. Generic over BufRead/Write; no filesystem or async code. |
| src/console.rs | Process-wide set_owned()/owned() flag; while a frontend owns diagnostic output, raw stderr warnings are suppressed. |
| src/httpc.rs | Minimal HTTP/1.1 client over rustls: caller-chosen socket addresses, is_public_ip check helper, redirects refused, response cap (256 KiB default), timeouts (10 s default), and errors that omit URL paths, queries and bodies. |
| src/inventory_detail.rs | DetailedInventory (hardware, OS, software, users), bound constants (MAX_SOFTWARE, MAX_DEVICES, MAX_USERS, MAX_FIELD_CHARS), sanitize() and volatile-field-insensitive content_hash(). |
| src/kvkk.rs | KVKK (Law 6698) KvkkPolicy, default disclosure notice, retention validation, and the append-only hash-chained LocalAccessLog (AccessEntry, purge, verify_chain). |
| src/lease.rs | TaskLease, LeaseRef, LeaseStore, ActiveLease, LeaseUse; also the private-mode, hash-chained AuditChain and verify_chain() for the worker audit log. |
| src/permission.rs | PermissionMode (auto-read, plan, ask, auto-all), parsing, display and interactive cycling. |
| src/policy.rs | WorkerPolicy, PathRules, NamedAction, ParamSpec, path/glob matching, named-action validation and execution, signed PolicyEnvelope creation/verification, atomic private writes, filesystem safety checks, and an embedded minimal TOML parser. |
| src/proxy_proto.rs | PROXY protocol v1/v2 parsing, trusted-CIDR allowlist, spoof detection for untrusted peers, timeouts, and PrefixedStream. |
| src/rpc.rs | JSON-RPC 2.0 IDs/errors, RpcClient, request/notification dispatch, response routing, EOF handling, frame-size limits, and error formatting. |
| src/tls.rs | TlsServerOptions, TlsClientOptions, TransportStream, PEM loading, build_tls_acceptor, build_tls_connector, accept_stream, connect_stream, host extraction, and the opt-in no-verification verifier. |
| src/update.rs | Signed UpdateManifest/UpdateArtifact, Ed25519 signature verification, version parsing/ordering, freshness/downgrade/min_from policy, artifact size/SHA-256 verification, and compiled-in update public keys. |

### Fleet modules (src/fleet/mod.rs)

| File | Responsibility |
|---|---|
| src/fleet/mod.rs | Declares health, hints, identity, proto, redact. |
| src/fleet/proto.rs | The fleet wire contract: protocol version, auth modes, challenge/response types, error codes, FleetServerConfig, FirstLine, WorkerHello, CtlHello, Welcome, WorkerInfo/WorkerView, WorkerCaps, RunTaskParams, AdvisorPolicy, exec/shell/file/tunnel/approval/control/configure/session parameter types, selectors, validation, base64/hex helpers, random/backoff helpers, constant-time comparison, and the capped line reader. |
| src/fleet/identity.rs | Ed25519 key generation, PKCS#8/public-key handling, domain-separated auth transcript signing/verification, WorkerCredentialFile load/save (0600, atomic), default identity path resolution, worker-ID sanitization and generation. |
| src/fleet/health.rs | WorkerHealth optional metrics, Linux /proc parsers, statvfs disk metrics, and health_level (ok/warn/crit). |
| src/fleet/hints.rs | Keyword-based next-step hints for identity, activation-token, approval and token-status errors; idempotent with_hint. |
| src/fleet/redact.rs | Secret redaction for session previews/history: PEM private-key blocks, bearer tokens, sensitive key/value pairs, known token prefixes, and Telegram bot tokens in URL paths. |

### Tool modules (src/tools/mod.rs)

| File | Responsibility |
|---|---|
| src/tools/mod.rs | Tool registry (HARNESS_TOOL_NAMES), JSON schemas for ls/read/edit/shell/search, execute_core_tool dispatch, ToolResult/ToolOutput, WorkspaceGuard, ScopeSet/ScopeGrant/ScopeGrantSpec (validated, time-boxed grants; attenuation for child sets), process-wide ToolOutputLimits, and the FNV-1a 64 ContentHasher. |
| src/tools/ignore.rs | IgnoreMatcher for .gitignore plus default ignored directories (.git, target, node_modules, __pycache__, .venv, .hg, .svn), and a memoized star/double-star/question-mark glob matcher. |
| src/tools/ls.rs | Tree listing with depth 1..4, hidden-file control, entry caps, directory-first sorting, ignore rules, and truncation reporting. |
| src/tools/read.rs | UTF-8 line-numbered reads with offset/limit, per-line character truncation, binary/BOM/non-UTF-8 rejection, CRLF/mixed/BOM/no-final-newline markers, content hash, and read_raw_slice for bounded raw text. |
| src/tools/edit.rs | Atomic whole-file writes, create/overwrite modes, single and atomic multi-edit replacement, expected_hash staleness checks, CRLF-aware matching/preservation, no-op rejection, protected .git paths, and a unified-diff preview. |
| src/tools/search.rs | Content and path-glob search, gitignore support, case-insensitive default, context lines, files_only, result/byte caps, binary/large-file skipping, and a pure-Rust Thompson-NFA MiniRegex. |
| src/tools/shell.rs | sh -c execution, timeout and head/tail output capture, bwrap sandbox construction, worktree/Rust-toolchain binds, optional rtk wrapping, streaming execution with backpressure gaps/cancel, and TerminalManager for buffered child processes. |
| src/tools/toolset.rs | Opt-in tool names (scope_request, design_review, design_edit, skill_read; not in HARNESS_TOOL_NAMES), ToolGroup (including opt-in Telegram), Toolset presets and the @group tool-spec parser. |

### Tests

| File | Responsibility |
|---|---|
| tests/tool_output_limits.rs | Integration test that changes the process-wide limits and verifies read, search, and shell honor them, then restores defaults. |

## 4. Core Types, Wire Protocols & Data Flows

### 4.1 Transport and RPC

- Fleet connections are TCP, optionally upgraded to TLS; TransportStream unifies
  Plain(TcpStream), ServerTls, and ClientTls, implementing AsyncRead/AsyncWrite.
- Application messages are newline-delimited JSON. read_line_capped enforces a per-line
  byte limit and treats an oversized line as a connection-fatal error;
  RpcClient::spawn_with_limit therefore closes the connection and fails all pending requests.
- RpcClient is bidirectional JSON-RPC 2.0: it sends requests/notifications, tracks pending
  responses in a map keyed by RpcId, and exposes incoming requests (IncomingRequest plus a
  single-use RpcResponder) and notifications (IncomingNotification).
- Responses and reverse requests are correlated by RpcId (Number or String). On EOF or reader
  failure, every pending request is failed with JSON-RPC error -32000 and later requests fail
  immediately.
- Reader diagnostics (unparseable lines, read errors, invalid IDs) are emitted as tracing events
  and also printed to stderr unless console::owned() is true.
- format_rpc_error avoids duplicating an already-forwarded "RPC error -NNNNN:" prefix.

### 4.2 Fleet handshake and worker authentication

The first line is a typed JSON object (type field), routed via FirstLine:

1. Worker connects and sends WorkerHello with protocol version, optional token, ID, nonce,
   version/OS/arch/hostname/cwd, tags, permission mode, workspace flag, WorkerCaps, and
   optional auth fields (auth_mode, pubkey, new_pubkey, worker_name).
2. Controller/admin sends CtlHello.
3. Server replies Welcome (ok, protocol, role, worker ID, heartbeat, server metadata, or error).
4. In ed25519 / rotate modes, the server sends AuthChallenge; the worker returns AuthResponse
   containing an Ed25519 signature over a domain-separated transcript:
   "mini_harness:worker-auth:v1", then NUL-separated worker ID, challenge, and nonce;
   rotate additionally appends "rotate" and the replacement public key.
5. After acceptance, the connection carries JSON-RPC traffic.

WorkerAuthMode has activate, ed25519, and rotate. Actual activation-token storage and
server-side approval logic are not implemented in this crate; the core provides the mode names,
transcript, signature verification, and credential-file mechanics.

### 4.3 Fleet message families

fleet/proto.rs defines the request/notification payloads used by the rest of the workspace:

- Prompt/task: RunTaskParams (backend/model/reasoning/timeout/thoughts/advisor/resume/skills). Pushed skills (PushedSkill) require WorkerCaps.skills.
- Streaming exec: ExecStreamParams, ExecCancelParams, fleet/exec_out chunks.
- PTY shell: shell/open, attach, detach, close, input, resize, ack.
- Introspection: worker/logs, worker/processes, worker/kill.
- Remote approval: PermissionRequestParams.
- Files: files/list, stat, read, write with chunked uploads.
- Sessions: list/history parameter caps.
- Worker lifecycle: worker/control (drain, undrain, shutdown, restart) and worker/configure;
  restart uses exit code 75.
- Port tunnels: tunnel/open, data, credit, close; desktop ports 5900 and 3389 trigger
  consent on the worker.
- Discovery/routing: Selector (all, tag:<name>, worker ID, comma-separated union).

Built-in error codes include invalid params (-32602), method not found (-32601), no workers
(-32001), worker busy (-32003), ACP capacity (-32004), disconnected (-32005), denied (-32006),
timeout (-32008), and target exists (-32009).

### 4.4 Main data flow

    TCP, optionally TLS (rustls)
    worker  <==============================================>  fleet server  <---->  controller/client
       |                                                          |
       |-- WorkerHello (typed JSON) ------------------------------>|
       |<---------------------------- Welcome ----------------------|
       |<------------------------ AuthChallenge --------------------|   ed25519 / rotate
       |--- AuthResponse (Ed25519 signature) --------------------->|
       |                                                          |
       |<=============== JSON-RPC 2.0, NDJSON ====================>|
       |<-- run_task / exec_stream / shell/* / files/* / tunnel/* -|
       |--- exec_out / permission_request / health(ping) --------->|
       |                                                          |
       |   workspace tools execute locally under policy/lease      |
       |   audit + access logs remain on the worker                |

Local tool flow:

    agent/client -> execute_core_tool(name, args)
                     |
                     v
              WorkspaceGuard (canonical root, traversal/symlink checks)
                     |
          +----------+-----------+-----------+-----------+
          |          |           |           |           |
         ls        read        edit       search      shell
          |          |           |           |      (bwrap optional)
          +----------+-----------+-----------+-----------+
                     |
                     v
            ToolResult { output, is_error }

Policy/lease flow:

    signed PolicyEnvelope --verify (sig, key_id, worker, serial, time)--> WorkerPolicy
    server-signed TaskLease --LeaseStore::grant--> active lease
    capability request ------LeaseStore::authorize--> LeaseUse + AuditChain entry

### 4.5 Important shared types

- Protocol/validation: FleetServerConfig, WorkerCaps, WorkerInfo, WorkerView, Selector,
  PortAllowlist, decode_tunnel_chunk, validate_worker_id, validate_session_id,
  validate_upload_id.
- Identity: WorkerCredentialFile, WorkerAuthMode, AuthChallenge, AuthResponse.
- Policy/lease: WorkerPolicy, PathRules, NamedAction, ParamSpec, PolicyEnvelope, TaskLease,
  LeaseRef, LeaseStore, LeaseUse.
- Privacy/audit: KvkkPolicy, AccessEntry, LocalAccessLog, AuditChain.
- Updates: UpdateManifest, UpdateArtifact, Version.
- Recording: CastHeader, CastEvent, CastEventKind, CastLimits, CastReader, CastWriter,
  Utf8ChunkDecoder.
- Tools: WorkspaceGuard, ScopeSet, ScopeGrant, ScopeGrantSpec, ScopeAccess, GrantOrigin, Toolset, ToolGroup, ToolOutputLimits, ToolResult, ContentHasher, LsArgs, ReadArgs,
  EditArgs/TextEdit, SearchArgs, ShellArgs, ShellChunk, StreamedExit.

## 5. Security & Operational Invariants

### TLS and transport

- TLS uses the ring provider installed once. Server config uses a PEM certificate chain and
  private key with no client certificate authentication.
- Client verification uses webpki-roots plus an optional custom CA. insecure_skip_verify
  installs NoCertificateVerification, which accepts the certificate and TLS 1.2/1.3 handshake
  signatures without validation; it is opt-in and should be treated as dangerous.
- Handshakes are bounded by a 10-second timeout. TCP nodelay is enabled.
- TlsClientOptions::is_enabled() is true if enabled, a CA is set, or verification is skipped;
  otherwise connect_stream stays plain TCP.

### Authentication and identity

- Worker authentication is Ed25519 challenge-response over a domain-separated transcript that
  binds worker ID, challenge, nonce, and (for rotation) the replacement public key.
- Persisted credentials are versioned (WORKER_CREDENTIAL_VERSION = 1), loaded only from files
  with no group/other permission bits (0600 or stricter), and must have pubkey_b64 matching
  the key derived from pkcs8_b64; comparison is constant-time.
- Saves are atomic (temp file plus rename) with mode 0600. Default path precedence is
  MINI_HARNESS_CONFIG_DIR, then XDG_CONFIG_HOME/mini_harness, then HOME/.config/mini_harness,
  then ./.mini_harness.
- Worker IDs are validated as [A-Za-z0-9._-]{1,64}, cannot be "all" or start with "tag:";
  generated IDs are <sanitized-worker>-<sanitized-host>-<6 hex> using a CSPRNG.

### Policy enforcement

- Policy parsing is fail-closed: unknown fields, duplicate keys/tables, unsupported TOML syntax,
  invalid globs, invalid actions, and unsupported versions are errors. Input is capped at 256 KiB.
- Path globs must be absolute or start with double-star, and may not contain "." or ".."
  segments. deny always wins over read, write, and allow_free_files.
- Named actions are executed without a shell: placeholders must be whole argv elements,
  values are type/character/pattern/range checked, NUL/CR/LF are rejected, a leading dash is
  blocked unless allowed, flag injection is prevented, and paths are canonicalized and symlink
  checked. argv[0] must be a literal absolute path.
- Action executables must be regular files, root-owned, and not group/other writable (Unix).
  Execution clears the environment, sets a fixed PATH and LC_ALL=C, uses cwd "/", null stdin,
  a new process group, and SIGKILLs the group on timeout. Output is capped at 1 MiB per stream
  while still draining the pipes.
- Signed policy updates verify in a fixed order: key ID/path safety, keys-directory and key-file
  permissions, payload size, base64 decoding, Ed25519 signature, payload type, worker binding,
  strictly increasing serial (replay/rollback protection), future-issue skew (300 s), expiry,
  and finally policy parsing plus envelope/policy serial agreement.
- Policy files and key directories/files that are group- or world-writable are refused.
  write_atomic_private writes mode 0600 via a uniquely named temp file, fsyncs, renames, and
  syncs the parent directory.

### Leases and audit

- Leases are in-memory only; dropping the store (disconnect/restart) revokes everything.
  Deadlines use monotonic Instant, so wall-clock changes cannot extend them.
- A lease binds lease ID, task ID, principal, worker ID, capability, issue/expiry, optional
  max_uses, and a server signature. Grants are rejected for wrong worker, unknown capability,
  future issue, expired/zero TTL, duplicate lease IDs, or capacity limits (256 active and
  16 384 remembered IDs). TTL is the minimum of requested lifetime, remaining validity, and the
  policy ceiling.
- Authorization requires a live deadline and matching capability; an optional LeaseRef
  additionally requires exact task, principal, and lease ID. The earliest-expiring matching
  lease is consumed. Exhausted leases are revoked; the seen-ID set prevents replay.
- AuditChain is append-only JSONL with mode 0600 and O_NOFOLLOW on Unix. Each entry includes
  a monotonic sequence number and the SHA-256 of the previous line, starting from 64 zeroes.
  verify_chain detects edited, inserted, reordered, or removed interior entries. Tail
  truncation is only detectable by comparing the head hash with a copy stored elsewhere.

### KVKK transparency and access logging

- Defaults are privacy-preserving: a Turkish/English disclosure notice, require_consent=true,
  recording_enabled=false, and 365-day retention (valid range 1..=3650 days).
- The disclosure notice must be non-empty. Retention is enforced by purge.
- LocalAccessLog is append-only JSONL (apart from retention purging) with mode 0600, fsync on
  append, and a per-entry prev_sha256 chain. Purge removes only a leading expired run so the
  remaining chain stays verifiable; a missing log reads as empty.
- Entries record event (session_start, session_end, rejected), kind (desktop, port-forward),
  requester, tunnel ID, port, consent outcome, optional duration, recording flag, detail, and
  chain hash.

### Update signing

- Update manifests are signed offline with Ed25519 over their exact bytes; the server holds no
  signing key. The worker accepts only signatures from compiled-in public keys.
- UPDATE_PUBKEYS is currently two all-zero placeholders; zero keys are ignored, so
  configured_pubkeys() is empty and all updates are rejected until release builds embed real
  keys. Rotation can keep an old key valid alongside a new one.
- Manifests are capped at 64 KiB, limited to 64 artifacts, and must have valid versions, exact
  64-hex SHA-256 values, and sane timestamps. Verification rejects bad/missing signatures,
  expiry, future created beyond 5 minutes of skew, equal/lower versions unless the signed
  manifest sets allow_downgrade, current versions below min_from, unknown targets, and artifact
  size/SHA-256 mismatches. Signatures may be base64 or 128 hex characters.

### PROXY protocol

- PROXY handling is disabled unless at least one trusted CIDR is configured.
- Trusted peers must send a valid v1 or v2 header within the header timeout (default 3 s);
  the header's source address becomes the effective client.
- Untrusted peers are briefly peeked (at most 12 bytes / 100 ms). A PROXY v1 prefix or v2
  signature is rejected as spoofing; anything else is passed through untouched.
- v1 lines are limited to 107 bytes including CRLF and require CRLF termination, valid UTF-8,
  the correct protocol/address family, and decimal ports without leading zeros. v2 payloads are
  limited to 520 bytes; only supported commands/families/protocols are accepted. PrefixedStream
  returns any bytes read past the header to downstream readers, so TLS/application parsing sees
  the original stream.

### Workspace tools and process isolation

- WorkspaceGuard canonicalizes the root and applies both lexical and canonical containment
  checks. It rejects traversal, symlink escapes, dangling symlinks on write, and parent
  traversal in non-existent write tails. allow_outside=true disables confinement intentionally.
- edit refuses .git/config, .git/hooks, and children of .git/hooks while confinement is enabled.
  It also refuses binary/non-UTF-8 content, ambiguous matches without replace_all, and no-op
  edits. Writes are temp-file plus fsync plus rename with existing permissions preserved.
- read rejects NUL-containing binaries and UTF-16/UTF-32 BOMs, reports CRLF/mixed endings and
  missing final newlines, and uses a content hash for optimistic concurrency.
- shell runs sh -c (or cmd /C on Windows) with a workspace-confined cwd. In confined mode,
  sandbox=false is rejected. With bwrap available, it uses --unshare-pid, --die-with-parent,
  read-only system/library/CA/resolver mounts, /dev, /proc, a tmpfs /tmp, a read-write
  workspace, read-only .git/hooks and .git/config, worktree gitdirs, and read-only
  HOME/.cargo and HOME/.rustup; --unshare-net is used when supported. If bwrap is unavailable,
  run_shell falls back to an env-only mode (HOME=workspace, host filesystem still accessible)
  and labels the result; build_interactive_shell_command fails closed (None) for confined
  workers without bwrap.
- Shell output is capped per stream with a head/tail buffer and explicit truncation markers.
  Streaming mode uses non-blocking sends, accounts dropped bytes as gaps, supports cancellation,
  and caps total forwarded bytes. TerminalManager keeps only bounded in-memory output and can
  wait/kill/release child processes.
- The process-wide tool output limits default to 65 536 read bytes, 20 480 shell bytes per
  stream, 200 search characters per line, and 65 536 search bytes.
- Optional rtk wrapping is controlled by MINI_HARNESS_RTK, MINI_HARNESS_RTK_BIN, or
  set_rtk_enabled; commands with shell syntax/builtins are not wrapped.

### Scope grants

- ScopeSet holds ScopeGrant entries with read or write access, an absolute expiry and optional max_uses. TTL is capped at 3600 s (SCOPE_GRANT_MAX_TTL_SECS) and a set holds at most 64 grants (SCOPE_MAX_GRANTS).
- insert validates a grant before storing it: the path must be absolute, canonical and existing (no symlink); it cannot be the filesystem root, $HOME or an ancestor of it, .git/hooks or .git/config, or overlap a credential directory (.ssh, .gnupg, .aws, .kube, ~/.config/mini_harness and similar).
- Grants of origin other than Parent may not cover a registered workspace root. Parent-origin grants may widen a child set (attenuate) up to its parent's scope.
- Writes into .mini_harness/skills and .mini_harness/manager/skills are refused even when granted.
- sweep_expired drops expired grants, end_task drops a task's grants, and active_grants lists the live ones.

### Recording format limits

- Only asciicast version 2 with a non-zero terminal size is accepted.
- CastReader defaults to 64 MiB per file and 1 MiB per line; it skips blank lines and unknown
  event codes, rejects malformed events, and stops after the first error.
- CastWriter appends a truncation marker when the size cap is reached and discards later events;
  event write errors are ignored (best-effort recording).

### Privacy helpers and framing

- redact_secrets removes PEM private-key blocks (including truncated/unclosed blocks), Bearer
  values, sensitive key=value / key: value forms, and known token prefixes at word boundaries
  when the token is at least 16 characters. It is used for session previews/history, not as a
  substitute for not collecting secrets.
- DetailedInventory::sanitize bounds list sizes and string lengths and strips control
  characters; content_hash ignores collection time, uptime, and the hash itself.
- random_hex_secure uses ring::rand::SystemRandom and errors on CSPRNG failure. random_hex
  first reads /dev/urandom and only falls back to a time/PID/counter hash, so it must not be
  treated as cryptographic randomness.
- Base64 helpers are strict; tunnel chunks reject empty, invalid, or over-16 KiB payloads.
- RPC and fleet frame limits, result caps, upload caps, approval caps, and tunnel/shell windows
  are all explicit constants in rpc.rs and fleet/proto.rs rather than implicit.

## 6. Testing

The crate is tested primarily with module-local unit tests and one integration test:

- 167 #[test] / #[tokio::test] functions live under src/, plus 1 integration test.
- fleet/proto.rs (17), proxy_proto.rs (17), tools/shell.rs (24), policy.rs (8),
  tools/edit.rs (8), rpc.rs (6), cast.rs (6), lease.rs (11), fleet/redact.rs (8), tools/read.rs (5),
  update.rs (5), and the remaining modules cover their local invariants.
- Cast tests cover header validation, event round trips, skipped/malformed lines, split UTF-8,
  reader limits and writer truncation.
- RPC tests use tokio::io::duplex to exercise concurrent/out-of-order responses, reverse
  requests, notifications, EOF failure, invalid-line skipping, and oversized-line closure.
- TLS unit coverage is limited to host extraction; this crate's tests do not perform a real
  TLS handshake.
- PROXY tests cover v1/v2 IPv4/IPv6, UNKNOWN/LOCAL/unspecified addresses, spoof rejection,
  pass-through, missing/closed/malformed/oversized headers, and disabled configuration.
- Policy tests cover TOML/JSON defaults, malformed/unknown input, placeholder/flag injection,
  deny precedence, symlink/path canonicalization, no-shell execution, environment clearing,
  timeouts, and signed-envelope replay/tamper/wrong-key cases.
- Lease/audit tests cover grant/use/binding, max_uses, monotonic TTL caps, revoke/task-end/
  clear, signed leases, tamper-evident audit chains, and 0600 permissions.
- KVKK tests cover privacy defaults, chained access logging, purging, and tamper detection.
- Update tests generate ephemeral Ed25519 keys with ring, then check signature/tamper,
  expiry/downgrade/equal-version/min_from, future timestamps, malformed shapes, version
  ordering, and hex/base64 signatures.
- Tool tests cover workspace escape/symlink protection, ignore/glob behavior, listing limits,
  read encodings/line endings/hashes, atomic edits/diffs/CRLF, search modes, sandbox command
  construction, streaming gaps/timeouts/cancellation, and output caps.
- tests/tool_output_limits.rs verifies that changing ToolOutputLimits affects read, search,
  and shell, then restores the defaults.
- Some tests are environment-sensitive: policy/shell tests use /usr/bin/* on Unix, and shell
  tests rely on sh and may take the bwrap or env-only path depending on the host.
