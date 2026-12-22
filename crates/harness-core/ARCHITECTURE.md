<!-- synced_at: 7461fc4 -->
# harness-core architecture

`harness-core` supplies the shared wire types and local mechanics used by the
server, worker, worker-lite, clients, agent runtime, and root CLI. Keeping these
contracts in a leaf crate gives both peers the same framing, validation and
limits. The crate has no workspace-crate dependencies or crate features.
Listeners, ACP sessions, PTY transport, admin HTTP routing and presentation live
in consuming crates. Core uses the `tracing` facade and leaves subscriber
installation to the application.

## Layers and ownership

| Layer | Modules and responsibilities |
|---|---|
| Fleet | `fleet` defines hello/authentication and RPC payloads, worker identity, health sampling, diagnostic hints and redaction. [Fleet internals](src/fleet/ARCH.md) |
| Transport | `proxy_proto` restores the effective peer behind an explicitly trusted proxy. `tls` wraps caller-owned TCP streams and exposes `TlsAcceptor`/`TlsConnector` aliases. `rpc` multiplexes requests, responses and notifications over newline-delimited JSON and provides JSON-RPC envelope builders (`rpc_result`, `rpc_error`, `BridgeToolCall`). `httpc` is a small HTTP/1.1 client over TCP or rustls. |
| Local policy | `policy` validates file and action rules and verifies signed policy updates. `lease` grants narrowly scoped, time-limited capabilities and maintains the worker audit chain. `net_policy` defines session grants and network, Podman and Git ceilings. |
| Workspace tools | `tools` defines the `Guarded`/`ApprovalPolicy`/`Gate` tool contract and `WorkspaceToolDescriptor` inventory (`ls`, `read`, `edit`, `shell`, `search`) plus `RemoteSpec` projections under a shared guard. Optional container, browser and web functions are composed by callers. [Tool internals](src/tools/ARCH.md) |
| Local state | `kvkk` defines transparency defaults and retention for the worker's access log. `paths` resolves config/data paths (`resolve_app_dir` for settings, REPL history, tokens and identity) and recognizes protected state. `private_file` provides shared 0700 directory creation and 0600 exclusive temp/sync/rename (`RenameMode`, `WriteStage`). `update` verifies manifests and fetched binaries. `inbox` is a bounded FIFO message queue (`Queued`/`Steer`) with source authorization, `<data>` wrapping with case-insensitive `</data` escaping, redacted previews and atomic owner-only snapshots. |
| Support | `cast` provides bounded asciicast v2 I/O. `inventory_detail` bounds inventory and hashes its stable fields. `console`, `error`, `mcp_ident`, `permission` and `sync` share diagnostic, tool naming, approval and lock handling conventions. |

See [API.md](API.md) for signatures, wire payloads, schemas and limits.

## Invariants and decisions

- Optional PROXY parsing precedes TLS. Trusted peers must supply a bounded
  header. When PROXY handling is enabled, apparent headers from untrusted peers
  are rejected. Pre-read stream bytes return to the downstream reader.
  TLS uses the ring provider, a PEM server chain/key and a client root store
  with optional custom CA. Verification bypass is explicit. Pairing requires
  TLS, while other users of the transport can select plain TCP.
- The hello/authentication exchange precedes bidirectional JSON-RPC. A client
  correlates responses by number or string ID and hands reverse requests to
  single-use responders. EOF or a fatal read failure drains pending requests.
  Oversized frames break framing and therefore close the connection. The
  frontend can claim console ownership to suppress the RPC stderr fallback.
- The small HTTP client uses addresses supplied by the caller and never follows
  redirects. This lets web callers enforce address pinning and revalidate each
  hop. Core HTTP diagnostics identify the endpoint without including its path,
  query or body. [Web internals](src/tools/web/ARCH.md)
- Worker policies fail closed on invalid or unknown fields. An explicit path
  denial wins. Named actions have a literal absolute executable and validated
  whole-argument substitutions. Direct execution keeps input out of the shell
  grammar. Unix checks ownership and write mode, and timeout cleanup kills the
  process group. Signed updates authenticate the envelope before parsing the
  policy and bind it to one worker, a strictly increasing serial and a validity
  window.
- The caller checks the worker policy ceiling before storing a lease. Leases
  are connection-local, use monotonic deadlines and remember used IDs until
  the store is dropped. A v2 path-scoped lease requires a trusted signature and
  is handled separately from ordinary capability authorization. Exhaustion,
  task end and disconnect bound the lifetime of granted access.
- `private_file` provides shared 0700 directory creation and 0600 exclusive
  temp-file/sync/rename (`KeepOpen`/`CloseFirst`/`SyncParent`) for caller-owned
  stores, while `identity` and `policy` retain their own private atomic writers.
  Audit and access logs are owner-only JSONL with hash links between entries. Audit sequence
  numbers and hashes detect interior edits, and detecting tail truncation
  requires a separately retained head. Access log retention removes an expired
  leading run, keeping the retained links checkable. These logs live on the
  worker. KVKK defaults require consent and disable recording.
- Updates authenticate exact manifest bytes with compiled-in Ed25519 public
  keys and validate freshness, version policy, target, artifact size and hash.
  Signing happens offline. The current all-zero key slots are ignored, so
  release builds need configured keys to accept updates.
- Workspace tools share one `workspace_tools!` descriptor inventory driving CLI subcommands (`WorkspaceCommand`), `schemars`-backed MCP schemas, `Guarded` surface dispatch (`Cli`, `LocalMcp`, `Acp`, `FleetWorker`), and opt-in `RemoteSpec` (`worker_*`) projections. Lexical path checks combine with canonical checks, and `ScopedToolCallParams` (`harness/tool_{preflight,call}_v1`) brings those confined checks to fleet workers. Grants can widen a task's path scope within explicit bounds. `ScopeSet::set_confined` (`WorkspaceGuard::confined`) is the strict form: no grants or outside access, host git and Podman off, no terminals, and a bwrap view of system directories plus the root only, with a minimal env and no unsandboxed fallback. Account and Telegram state, human-owned policy files, protected skill paths and secret paths have separate guards. Configurable output limits and bounded shell buffers limit how much text leaves the tools.
- Asciicast reading validates a v2 header and terminal size, bounds input and
  stops at the first malformed event. Best-effort recording reserves room for a
  truncation marker. Inventory strips control characters and hashes data without
  volatile collection time and uptime. Redaction protects previews and errors.
  Callers keep secrets out of collected data and treat returned text as untrusted.

## Operational details

- Persistent paths are supplied by callers. The identity path has a config
  directory fallback, and `paths` provides shared XDG and environment-based
  resolvers. Process-wide mutable state includes tool output limits, the
  console ownership flag, rtk selection, cached sandbox probes and small
  counters.
- Use `random_hex_secure` for security-sensitive IDs. `random_hex` has a
  non-cryptographic fallback if the OS random source fails.
- On Unix the crate uses `libc` for filesystem metadata and process-group
  cleanup. Linux supplies `/proc` health metrics and the bwrap confinement
  path. Tests cover local codecs, RPC framing and concurrency, PROXY parsing,
  policy and lease validation, logs, recordings, updates and workspace tools.
  `tests/tool_output_limits.rs` checks that read, search and shell observe
  changes to the process-wide caps. Shell and action coverage depends on host
  executables and available sandbox support.
