<!-- synced_at: 970cefe -->
# worker-lite — API

`worker-lite` is a **binary** crate (`src/main.rs` only); it exposes no Rust library API. Its
public contract is the CLI plus the fleet protocol it serves through the shared `worker` runtime.
Verified from `crates/worker-lite/src/main.rs` and `Cargo.toml`.

The daemon flags and subcommand grammar are defined in the `worker` crate and are inherited here:
- `WorkerArgs` → crates/worker/API.md#WorkerArgs
- `WorkerSubcommand` → crates/worker/API.md#WorkerSubcommand
- `WorkerConfig` → crates/worker/API.md#WorkerConfig

## Binary

```toml
[[bin]]
name = "worker-lite"
path = "src/main.rs"
```
```
worker-lite [WORKER_ARGS] [SUBCOMMAND]
```
`--version` and `--help` come from `clap` (`name = "worker-lite"`); the about text is "Minimal fleet
worker daemon (exec, files, health, inventory; no ACP/PTY)".

### `struct Cli` (private, `clap::Parser`)
```rust
struct Cli {
    #[command(flatten)] args: worker::cli::WorkerArgs,
    #[command(subcommand)] action: Option<worker::cli::WorkerSubcommand>,
}
```

## Entry point

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()>;
```

Behavior:
1. Parse `Cli`.
2. If a subcommand is present, `run_action(action)` runs it and returns.
3. Otherwise `cli.args.into_config()?` → `worker::fleet::worker::WorkerConfig`, then
   `run_worker(cfg).await` → `i32` status code. A nonzero code calls `std::process::exit(code)`.

## Subcommands (`run_action`)

```rust
fn run_action(action: worker::cli::WorkerSubcommand) -> anyhow::Result<()>;
```

| Variant | Dispatch | Observable behavior |
|---|---|---|
| `PolicyKeygen(args)` | `worker::policy_cli::keygen(args)` | Generates a policy signing key. |
| `PolicySign(args)` | `worker::policy_cli::sign(args)` | Signs a policy file. |
| `AccessLog(args)` | `worker::cli::print_access_log(args)` | Prints the access log. |
| `Install(args)` | `worker::install::install(args)` | Prints profile, binary/unit/token/identity paths, the unit body, and `post_install_steps`; notes when it was a dry run (`!report.wrote`). |
| `Uninstall(args)` | `worker::install::uninstall(args)` | Prints `removed`/`missing` paths and a dry-run note. |

Argument structs (`args`) are defined in the `worker` crate:
- `PolicyKeygen`/`PolicySign` arg types → crates/worker/API.md
- `AccessLog` arg type → crates/worker/API.md
- `InstallArgs`/`UninstallArgs` and `InstallReport { profile, binary_path, unit_path, token_path,
  identity_path, unit, wrote }` / `UninstallReport { removed, missing, wrote }` → crates/worker/API.md

## Served fleet surface (via shared `worker` runtime)

Capabilities advertised by the lite build (`cfg!(feature = "acp") == false`,
`cfg!(all(unix, feature = "shell-pty")) == false`):

| Capability | Value |
|---|---|
| `prompt` | `false` |
| `sessions` | `false` |
| `shell_pty`, `shell_reattach` | `false` |
| `exec_stream` | `true` |
| `introspect` | `true` |
| `files` | `true` |
| `ed25519_auth` | `true` |
| `remote_approval` | `permission == Ask` |
| `upload` | `allow_remote_upload` |
| `configure` | `managed` |
| `scope`, `skills` | `false` |
| `subdir` | advertised, but subdir tasks run through `fleet/run_task` (unsupported here) |

Advertised tools: derived from `harness_core::tools::workspace_tool_names(WorkspaceSurface::FleetWorker)`
(strictly a subset of `CORE_WORKSPACE_TOOLS`: currently `ls`, `read`, `edit`, `shell`, `search`;
no ACP agent tools are compiled into `worker-lite`). RPC methods such as `worker/ping`, `worker/inventory_collect`,
`fleet/exec_stream`, `files/list`, `files/stat`, `files/read`, and `files/write` (only with
`--allow-remote-upload`) are implemented by the `worker` crate → crates/worker/API.md.

## Error conditions & preconditions

- Subcommands and daemon config are fallible (`anyhow::Result`); e.g. `into_config()` validates
  worker flags.
- Without `acp`: `fleet/run_task`, `sessions/list`, `sessions/history` return
  `ERR_INVALID_PARAMS: "not supported by worker-lite"`.
- Without `shell-pty`: `shell/*` handlers deny the request.
- A non-Unix host cannot compile the PTY paths; the lite binary still builds with core tools.
- Unlike the full `worker`, this binary does **not** call
  `harness_agent::tools::subagent_pool::shutdown_session_pool()` (no ACP pool exists).
