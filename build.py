#!/usr/bin/env python3
"""mini_harness build/test/run helper (stdlib only). Run ./build.py --help for usage."""
import os
import re
import shlex
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT / "scripts"))
import remote  # noqa: E402

BIN_NAME = "mini_harness"
COLOR = sys.stdout.isatty() and (os.name != "nt" or os.environ.get("WT_SESSION") or os.environ.get("ANSICON"))

VARIANTS = {
    "full": [],
    "worker": ["--no-default-features", "--features", "worker"],
    "client": ["--no-default-features", "--features", "client"],
    "edge": ["--no-default-features", "--features", "worker,client"],
}

MATRIX_CASES = [
    ("full", VARIANTS["full"]),
    ("worker", VARIANTS["worker"]),
    ("client", VARIANTS["client"]),
    ("edge", VARIANTS["edge"]),
    ("server", ["--no-default-features", "--features", "server"]),
]

FORBIDDEN_WORKER_CRATES = ("ratatui", "crossterm", "rcgen")

USAGE = """\
Usage: build.py [--dry-run] [--remote[=HOST] | --local] <command> [args...]

Commands:
  ./build.py doctor                 check remote SSH/toolchain/arch/glibc (or local toolchain)
  ./build.py check  [cargo args]    cargo check --all-targets [args...]
  ./build.py test   [cargo args]    cargo test --all-targets [args...]
  ./build.py clippy                 cargo clippy --all-targets -- -D warnings
  ./build.py verify                 run test --all-targets and clippy --all-targets -- -D warnings
  ./build.py build  [--release]     build mini_harness (fetches to target/<profile>/mini_harness)
  ./build.py build-worker [args]    build slim worker binary (--profile release-slim)
  ./build.py build-client [args]    build slim client binary (--profile release-slim)
  ./build.py build-edge   [args]    build slim worker+client binary (--profile release-slim)
  ./build.py matrix                 run clippy across all 5 feature combinations + worker tree check
  ./build.py web                    build the web admin frontend locally
  ./build.py run    [--release] [-- args...]
                                    build mini_harness, fetch locally, and execute it here
  ./build.py serve  [--release] [-- serve args...]
                                    build on remote host and run `mini_harness serve` on that host
  -h, --help                        show this help

Options:
  --remote[=HOST]  run cargo on the remote host (default: ON via remotes.env / EFE_REMOTE_HOST)
  --local          run cargo locally instead of on the remote host
  --dry-run        print commands instead of running them
"""


class Fail(Exception):
    def __init__(self, msg, code=1, usage=False):
        super().__init__(msg)
        self.code = code
        self.usage = usage


class Ctx:
    dry = False
    remote = None  # remote.Remote when remote execution is enabled


def paint(code, s):
    return f"\033[{code}m{s}\033[0m" if COLOR else s


def step(msg):
    print(f"{paint('1;36', '==>')} {msg}", flush=True)


def run_local(cmd, cwd=ROOT, capture=False):
    if Ctx.dry:
        print("[dry-run] " + shlex.join(str(c) for c in cmd), flush=True)
        return ""
    try:
        r = subprocess.run([str(c) for c in cmd], cwd=cwd, text=capture, capture_output=capture)
    except FileNotFoundError:
        raise Fail(f"command not found: {cmd[0]}")
    except KeyboardInterrupt:
        raise Fail("interrupted", 130)
    if r.returncode != 0:
        if capture and r.stderr:
            print(r.stderr, file=sys.stderr, end="")
        raise Fail(f"command failed ({r.returncode}): {shlex.join(str(c) for c in cmd)}", r.returncode)
    return r.stdout if capture else ""


def need_local_cargo():
    if not shutil.which("cargo"):
        raise Fail("cargo not found locally (install rustup or omit --local)")


def remote_cargo(sub, args, fetch_names=None):
    r = Ctx.remote
    try:
        code = r.cargo(sub, args)
        if code != 0:
            raise Fail(f"remote cargo {sub} failed ({code})", code)
        if fetch_names:
            profile = remote.profile_dir(args)
            r.fetch(profile, dest=remote.local_profile_dir(profile), names=fetch_names)
    except remote.RemoteError as e:
        raise Fail(str(e))


def cmd_doctor(extra):
    if extra:
        raise Fail(f"unexpected arguments for doctor: {' '.join(extra)}", 2, usage=True)
    if Ctx.remote:
        step(f"doctor on {Ctx.remote.host}")
        if Ctx.dry:
            print(f"[dry-run] scripts/remote.py --host {Ctx.remote.host} doctor", flush=True)
            return
        code = Ctx.remote.doctor()
        if code != 0:
            raise Fail("remote doctor reported problems", code)
        return
    step("local doctor")
    need_local_cargo()
    run_local(["cargo", "--version"])
    run_local(["rustc", "--version"])


def cmd_check(extra):
    args = ["--all-targets", *extra]
    if Ctx.remote:
        step(f"cargo check {' '.join(args)} on {Ctx.remote.host}")
        remote_cargo("check", args)
    else:
        need_local_cargo()
        step(f"cargo check {' '.join(args)}")
        run_local(["cargo", "check", *args])


def cmd_test(extra):
    args = ["--all-targets", *extra]
    if Ctx.remote:
        step(f"cargo test {' '.join(args)} on {Ctx.remote.host}")
        remote_cargo("test", args)
    else:
        need_local_cargo()
        step(f"cargo test {' '.join(args)}")
        run_local(["cargo", "test", *args])


def cmd_clippy(extra):
    if extra:
        if "--" in extra:
            args = ["--all-targets", *extra]
        else:
            args = ["--all-targets", *extra, "--", "-D", "warnings"]
    else:
        args = ["--all-targets", "--", "-D", "warnings"]
    if Ctx.remote:
        step(f"cargo clippy {' '.join(args)} on {Ctx.remote.host}")
        remote_cargo("clippy", args)
    else:
        need_local_cargo()
        step(f"cargo clippy {' '.join(args)}")
        run_local(["cargo", "clippy", *args])


def cmd_verify(extra):
    if extra:
        raise Fail(f"unexpected arguments for verify: {' '.join(extra)}", 2, usage=True)
    cmd_test([])
    cmd_clippy([])


def cmd_build(extra):
    build_args = ["--bin", BIN_NAME, *extra]
    if Ctx.remote:
        profile = remote.profile_dir(build_args)
        step(f"build {BIN_NAME} ({profile}) on {Ctx.remote.host}")
        remote_cargo("build", build_args, fetch_names=[BIN_NAME])
    else:
        need_local_cargo()
        step(f"cargo build {' '.join(build_args)}")
        run_local(["cargo", "build", *build_args])


def _build_slim_variant(name, extra):
    has_profile = any(a == "--profile" or a.startswith("--profile=") for a in extra)
    profile_args = [] if has_profile else ["--profile", "release-slim"]
    cmd_build([*profile_args, *VARIANTS[name], *extra])


def cmd_build_worker(extra):
    _build_slim_variant("worker", extra)


def cmd_build_client(extra):
    _build_slim_variant("client", extra)


def cmd_build_edge(extra):
    _build_slim_variant("edge", extra)


def cmd_matrix(extra):
    if extra:
        raise Fail(f"unexpected arguments for matrix: {' '.join(extra)}", 2, usage=True)
    for name, flags in MATRIX_CASES:
        step(f"matrix clippy: {name}")
        cmd_clippy(list(flags))

    tree_args = ["tree", "--no-default-features", "--features", "worker"]
    step("matrix tree check: worker has no ratatui/crossterm/rcgen")
    if Ctx.remote:
        try:
            Ctx.remote.sync()
            if Ctx.dry:
                Ctx.remote.ssh(Ctx.remote.remote_cmd(tree_args), capture=True)
                return
            r = Ctx.remote.ssh(Ctx.remote.remote_cmd(tree_args), capture=True)
        except remote.RemoteError as e:
            raise Fail(str(e))
        if r.returncode != 0:
            if r.stderr:
                print(r.stderr, file=sys.stderr, end="")
            raise Fail(f"remote cargo tree failed ({r.returncode})", r.returncode)
        tree_out = r.stdout
    else:
        need_local_cargo()
        tree_out = run_local(["cargo", *tree_args], capture=True)

    if Ctx.dry:
        return

    found = [
        crate
        for crate in FORBIDDEN_WORKER_CRATES
        if re.search(rf"(?:^|[^a-zA-Z0-9_-]){re.escape(crate)}\s+v\d", tree_out, re.MULTILINE)
    ]
    if found:
        raise Fail(f"worker feature dependency tree unexpectedly includes: {', '.join(found)}")
    step("worker dependency tree is clean")


def cmd_web(extra):
    if extra:
        raise Fail(f"unexpected arguments for web: {' '.join(extra)}", 2, usage=True)
    web_dir = ROOT / "web"
    if not web_dir.is_dir():
        raise Fail(f"web directory not found at {web_dir}")
    if shutil.which("bun"):
        step("web build (bun)")
        run_local(["bun", "install"], cwd=web_dir)
        run_local(["bun", "run", "build"], cwd=web_dir)
    elif shutil.which("npm"):
        step("web build (npm)")
        run_local(["npm", "--prefix", "web", "run", "build"], cwd=ROOT)
    else:
        raise Fail("neither bun nor npm found in PATH")


def cmd_run(extra):
    if "--" in extra:
        i = extra.index("--")
        build_extra, prog_args = extra[:i], extra[i + 1:]
    else:
        build_extra, prog_args = list(extra), []

    build_args = ["--bin", BIN_NAME, *build_extra]
    if Ctx.remote:
        profile = remote.profile_dir(build_args)
        step(f"build {BIN_NAME} ({profile}) on {Ctx.remote.host}")
        remote_cargo("build", build_args, fetch_names=[BIN_NAME])
        exe = remote.local_profile_dir(profile) / BIN_NAME
        step(f"run {exe}")
        if Ctx.dry:
            print(f"[dry-run] (cd {ROOT} && {shlex.join([str(exe), *prog_args])})", flush=True)
            return
        try:
            code = subprocess.run([str(exe), *prog_args], cwd=ROOT).returncode
        except KeyboardInterrupt:
            raise Fail("interrupted", 130)
        if code != 0:
            raise Fail(f"{BIN_NAME} exited with {code}", code)
    else:
        need_local_cargo()
        cmd = ["cargo", "run", *build_args]
        if prog_args:
            cmd += ["--", *prog_args]
        step(shlex.join(cmd))
        run_local(cmd)


def cmd_serve(extra):
    if "--" in extra:
        i = extra.index("--")
        build_extra, serve_args = extra[:i], extra[i + 1:]
    else:
        build_extra, serve_args = list(extra), []

    build_args = ["--bin", BIN_NAME, *build_extra]
    if Ctx.remote:
        r = Ctx.remote
        profile = remote.profile_dir(build_args)
        step(f"build {BIN_NAME} ({profile}) on {r.host}")
        remote_cargo("build", build_args)
        remote_exe = f"./target/{profile}/{BIN_NAME}"
        serve_cmd = shlex.join([remote_exe, "serve", *serve_args])
        step(f"serve on {r.host}: {serve_cmd}")
        inner = f"cd {r.rdir} && exec {serve_cmd}"
        code = r.ssh(f"bash -lc {shlex.quote(inner)}", tty=True)
        if code != 0:
            raise Fail(f"remote serve exited with {code}", code)
    else:
        need_local_cargo()
        cmd = ["cargo", "run", *build_args, "--", "serve", *serve_args]
        step(shlex.join(cmd))
        run_local(cmd)


COMMANDS = {
    "doctor": cmd_doctor,
    "check": cmd_check,
    "test": cmd_test,
    "clippy": cmd_clippy,
    "verify": cmd_verify,
    "build": cmd_build,
    "build-worker": cmd_build_worker,
    "build-client": cmd_build_client,
    "build-edge": cmd_build_edge,
    "matrix": cmd_matrix,
    "web": cmd_web,
    "run": cmd_run,
    "serve": cmd_serve,
}


def main(argv):
    use_remote = True
    remote_host = None
    filtered = []
    parsing_flags = True

    for arg in argv:
        if parsing_flags and arg == "--":
            parsing_flags = False
            filtered.append(arg)
            continue
        if parsing_flags and arg == "--dry-run":
            Ctx.dry = True
            continue
        if parsing_flags and arg == "--local":
            use_remote = False
            continue
        if parsing_flags and (arg == "--remote" or arg.startswith("--remote=")):
            use_remote = True
            if "=" in arg:
                remote_host = arg.split("=", 1)[1] or None
            continue
        filtered.append(arg)

    if not filtered or filtered[0] in ("-h", "--help", "help"):
        print(USAGE)
        return 0

    sub, extra = filtered[0], filtered[1:]
    if sub not in COMMANDS:
        raise Fail(f"unknown command {sub!r}", 2, usage=True)

    if use_remote and sub != "web":
        try:
            Ctx.remote = remote.Remote(remote_host, dry=Ctx.dry)
        except remote.RemoteError as e:
            raise Fail(str(e))

    COMMANDS[sub](extra)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except Fail as f:
        if f.usage:
            print(USAGE, file=sys.stderr)
        print(f"{paint('1;31', 'error:')} {f}", file=sys.stderr)
        sys.exit(f.code)
    except KeyboardInterrupt:
        sys.exit(130)
