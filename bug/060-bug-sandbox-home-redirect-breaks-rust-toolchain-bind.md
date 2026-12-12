# [BUG] Shell sandbox binds ~/.cargo and ~/.rustup but redirects HOME to the workspace, so cargo never works

- **Type:** bug
- **Found:** 2026-12-12 (live check with `mini_harness tool shell` on efeserver)

## Observed

```
$ mini_harness tool --cwd . shell 'echo HOME=$HOME; cargo --version'
sandbox=bwrap (net=off)
HOME=/home/efe/projeler/mini_harness
error: rustup could not choose a version of cargo to run, because one wasn't specified explicitly, and no default is configured.
```

`rust_toolchain_bind_args()` (`crates/harness-core/src/tools/shell.rs` ~line 935) read-only binds the real `/home/efe/.cargo` and `/home/efe/.rustup`, but the sandboxed process gets `HOME=<workspace>` and no `CARGO_HOME` / `RUSTUP_HOME`. rustup therefore looks in `<workspace>/.rustup` (an empty dir that the sandbox itself caused to be created) and finds no default toolchain. The bind is dead weight.

Side effect: tools that respect `$HOME` create junk in the repository root (`.rustup/`, `.cache/`, `.local/`, `.bun/` — some are already listed in `.gitignore` as a workaround; `e57ecf6` removed a stray `.rustup`).

AGENTS.md §2/§4 still says "cargo cannot run inside the sandbox because bwrap hides $HOME" — partially stale: $HOME is not hidden, it is redirected.

## Affected

- `crates/harness-core/src/tools/shell.rs` (`rust_toolchain_bind_args`, bwrap arg builder ~line 1075–1135, env setup for the sandboxed shell)
- `AGENTS.md` §2 "Öğrenilen Sınırlama", §4 "`bwrap` Sandbox & `$HOME`"

## Acceptance criteria

- Inside the sandbox, `cargo --version` and `cargo check --offline` (with an already-populated registry) work: set `CARGO_HOME=/home/<user>/.cargo` and `RUSTUP_HOME=/home/<user>/.rustup` to the bound paths (read-only is fine for the toolchain; give cargo a writable `CARGO_TARGET_DIR` inside the workspace and, if needed, a writable registry cache overlay or `--offline`).
- No dotfile junk is created in the workspace root by sandboxed tools (point `XDG_CACHE_HOME` etc. at a tmpfs or a gitignored `.mini_harness/tmp`).
- AGENTS.md updated to describe the real behaviour.
- Regression test in harness-core asserting the env vars are set when the dirs exist.
