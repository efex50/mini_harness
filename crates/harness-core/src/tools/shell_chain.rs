//! Pure planning for the shell tool's host routing: chain splitting, step classification and the
//! hardening applied to host processes.
//!
//! The workspace is writable by sandboxed code, so everything here is allowlist based: whatever
//! is not positively recognised stays in the sandbox.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use anyhow::bail;
use tokio::process::Command;

use crate::net_policy::{NetMode, PodmanLimits};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChainOp {
    Start,
    Seq,
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChainSegment {
    pub op: ChainOp,
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChainStep {
    Cd(String),
    HostExec { prog: String, args: Vec<String> },
    Sandbox(String),
}

/// Words whose effect spans segments, so a chain containing them cannot be run piecewise.
const STATEFUL_WORDS: &[&str] = &[
    "!", "case", "do", "done", "elif", "else", "esac", "eval", "exec", "exit", "export", "fi",
    "for", "function", "if", "return", "set", "source", ".", "then", "trap", "until", "unset",
    "while",
];

fn is_splittable_segment(raw: &str) -> bool {
    let mut words = raw.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    let bare_assignment = first.contains('=') && words.next().is_none();
    !bare_assignment && !STATEFUL_WORDS.contains(&first)
}

/// Splits on unquoted `;`, `&&` and `||`. `None` for empty input, unmatched quotes and any
/// construct (grouping, substitution, heredoc, newline, ...) that splitting could misread.
pub(super) fn parse_chain(cmd: &str) -> Option<Vec<ChainSegment>> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut op = ChainOp::Start;
    let mut quote: Option<char> = None;
    let mut chars = cmd.trim().chars().peekable();

    while let Some(c) = chars.next() {
        let next = chars.peek().copied();
        if let Some(q) = quote {
            if q == '"' {
                if c == '`' || (c == '$' && matches!(next, Some('(' | '{'))) {
                    return None;
                }
                if c == '\\' {
                    current.push(c);
                    current.push(chars.next()?);
                    continue;
                }
            }
            if c == q {
                quote = None;
            }
            current.push(c);
            continue;
        }
        let word_start = current.chars().last().is_none_or(char::is_whitespace);
        let next_op = match c {
            '\'' | '"' => {
                quote = Some(c);
                None
            }
            '\\' => {
                let escaped = chars.next()?;
                if escaped == '\n' {
                    return None;
                }
                current.push(c);
                current.push(escaped);
                continue;
            }
            '(' | ')' | '`' | '\n' | '\r' => return None,
            '#' if word_start => return None,
            '{' | '}' if word_start && next.is_none_or(|n| n.is_whitespace() || n == ';') => {
                return None;
            }
            '<' if next == Some('<') => return None,
            '$' if next == Some('\'') => return None,
            ';' => Some(ChainOp::Seq),
            '&' if next == Some('&') => {
                chars.next();
                Some(ChainOp::And)
            }
            '|' if next == Some('|') => {
                chars.next();
                Some(ChainOp::Or)
            }
            // `>|`, `>&`, `<&` are redirections, not separators.
            '>' | '<' if matches!(next, Some('|' | '&')) => {
                current.push(c);
                current.extend(chars.next());
                continue;
            }
            _ => None,
        };
        match next_op {
            Some(next_op) => {
                let raw = current.trim();
                if !is_splittable_segment(raw) {
                    return None;
                }
                segments.push(ChainSegment {
                    op,
                    raw: raw.to_string(),
                });
                current.clear();
                op = next_op;
            }
            None => current.push(c),
        }
    }
    if quote.is_some() {
        return None;
    }
    let raw = current.trim();
    if raw.is_empty() {
        // Only a trailing `;` may leave the last segment empty.
        if op != ChainOp::Seq {
            return None;
        }
    } else {
        if !is_splittable_segment(raw) {
            return None;
        }
        segments.push(ChainSegment {
            op,
            raw: raw.to_string(),
        });
    }
    (!segments.is_empty()).then_some(segments)
}

/// Quote-aware argv of a plain command; `None` if a shell would do more than split and unquote.
fn parse_argv(raw: &str) -> Option<Vec<String>> {
    let mut argv = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => argv.extend(word.take()),
            '\'' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '\'' => break,
                        other => word.push(other),
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '"' => break,
                        '$' | '`' => return None,
                        '\\' => match chars.next()? {
                            e @ ('"' | '\\' | '$' | '`') => word.push(e),
                            '\n' => {}
                            other => word.extend(['\\', other]),
                        },
                        other => word.push(other),
                    }
                }
            }
            '\\' => match chars.next()? {
                '\n' => return None,
                other => word.get_or_insert_with(String::new).push(other),
            },
            '|' | '&' | ';' | '>' | '<' | '$' | '`' | '*' | '?' | '[' | '{' | '}' | '(' | ')'
            | '!' | '\n' | '\r' => return None,
            '#' if word.is_none() => return None,
            other => word.get_or_insert_with(String::new).push(other),
        }
    }
    argv.extend(word);
    Some(argv)
}

/// An argument (or `--flag=value`) that names something outside the current directory tree.
fn escapes_tree(arg: &str) -> bool {
    let value = match arg.split_once('=') {
        Some((flag, value)) if flag.starts_with('-') => value,
        _ => arg,
    };
    let attached_path = arg.starts_with('-') && !arg.starts_with("--") && arg.contains('/');
    attached_path || value.starts_with(['/', '~']) || value.split('/').any(|part| part == "..")
}

/// Long options that execute programs or reach arbitrary files. Git accepts abbreviations, so
/// any prefix of these is rejected too.
const GIT_DENIED_LONG: &[&str] = &[
    "config",
    "exec",
    "ext-diff",
    "extcmd",
    "file",
    "git-dir",
    "no-index",
    "open-files-in-pager",
    "output",
    "pathspec-from-file",
    "receive-pack",
    "separate-git-dir",
    "template",
    "textconv",
    "upload-pack",
    "work-tree",
];

const GIT_SUBCOMMANDS: &[&str] = &[
    "add",
    "blame",
    "branch",
    "checkout",
    "cherry-pick",
    "clone",
    "commit",
    "describe",
    "diff",
    "fetch",
    "log",
    "ls-files",
    "ls-remote",
    "merge",
    "mv",
    "pull",
    "push",
    "rebase",
    "reflog",
    "remote",
    "reset",
    "restore",
    "rev-parse",
    "revert",
    "rm",
    "shortlog",
    "show",
    "stash",
    "status",
    "switch",
    "tag",
];

/// Whether any short-option cluster (before `--`) contains one of `letters`.
fn has_short(args: &[String], letters: &[char]) -> bool {
    args.iter()
        .take_while(|a| *a != "--")
        .any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains(letters))
}

fn git_args_allowed(args: &[String]) -> bool {
    let mut rest = args;
    if rest.first().is_some_and(|a| a == "--no-pager") {
        rest = &rest[1..];
    }
    let Some((sub, rest)) = rest.split_first() else {
        return false;
    };
    if sub == "--version" {
        return rest.is_empty();
    }
    // Requiring a subcommand here rejects every global option (`-c`, `-C`, `--git-dir`, ...).
    if !GIT_SUBCOMMANDS.contains(&sub.as_str()) {
        return false;
    }
    let denied_short: &[char] = match sub.as_str() {
        "clone" => &['c', 'u'],
        "commit" => &['F', 't'],
        "tag" => &['F'],
        "rebase" => &['x'],
        "ls-remote" => &['u'],
        _ => &[],
    };
    let denied_long = |a: &String| {
        a.strip_prefix("--").is_some_and(|long| {
            let name = long.split('=').next().unwrap_or(long);
            !name.is_empty()
                && GIT_DENIED_LONG
                    .iter()
                    .any(|d| d.starts_with(name) || name.starts_with(d))
        })
    };
    !has_short(rest, denied_short) && !rest.iter().any(|a| denied_long(a) || escapes_tree(a))
}

/// `gh` aliases, extensions, `api` and `auth` can run programs or print tokens.
fn gh_args_allowed(args: &[String]) -> bool {
    let Some((group, rest)) = args.split_first() else {
        return false;
    };
    if group == "--version" {
        return rest.is_empty();
    }
    let verb = rest.first().map(String::as_str).unwrap_or_default();
    let group_ok = match group.as_str() {
        "pr" | "issue" => !verb.is_empty(),
        "run" => matches!(verb, "list" | "view" | "watch" | "rerun"),
        "repo" | "release" => matches!(verb, "list" | "view"),
        "workflow" => matches!(verb, "list" | "view" | "run"),
        _ => false,
    };
    let denied = |a: &String| {
        let name = a.split('=').next().unwrap_or(a);
        matches!(
            name,
            "--" | "--body-file" | "--notes-file" | "--template" | "--input" | "--recover"
        ) || escapes_tree(a)
    };
    group_ok && !has_short(rest, &['F', 'T']) && !rest.iter().any(denied)
}

/// Registry references only: other transports read or write host paths.
fn is_image_ref(arg: &str) -> bool {
    const TRANSPORTS: &[&str] = &[
        "dir:",
        "docker-archive:",
        "docker-daemon:",
        "oci:",
        "oci-archive:",
        "containers-storage:",
        "ostree:",
        "sif:",
    ];
    !arg.starts_with('-') && !escapes_tree(arg) && !TRANSPORTS.iter().any(|t| arg.starts_with(t))
}

/// Walks `run`/`create`/`build` options: `valued` take a value, `switches` do not. Returns the
/// index of the first positional argument, or `None` for any option not listed.
fn walk_options(args: &[String], switches: &[&str], valued: &[&str]) -> Option<usize> {
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        if !arg.starts_with('-') {
            return Some(i);
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        if switches.contains(&name) && inline.is_none() {
            i += 1;
            continue;
        }
        if !valued.contains(&name) {
            return None;
        }
        let value = match inline {
            Some(value) => value,
            None => {
                i += 1;
                args.get(i)?.as_str()
            }
        };
        let ok = match name {
            // Without `=` the value would be copied from the host environment.
            "-e" | "--env" | "--build-arg" => value.contains('='),
            "--network" | "--net" => value == "none",
            "-f" | "--file" => !escapes_tree(value),
            _ => true,
        };
        if !ok {
            return None;
        }
        i += 1;
    }
    None
}

fn podman_args_allowed(args: &[String]) -> bool {
    let Some((sub, rest)) = args.split_first() else {
        return false;
    };
    match sub.as_str() {
        "--version" | "version" | "info" => rest.is_empty(),
        "run" | "create" => walk_options(
            rest,
            &[
                "--rm",
                "-d",
                "--detach",
                "-i",
                "-t",
                "-it",
                "--read-only",
                "--init",
            ],
            &[
                "--name",
                "-e",
                "--env",
                "-p",
                "--publish",
                "-w",
                "--workdir",
                "--entrypoint",
                "--network",
                "--net",
                "--platform",
                "-l",
                "--label",
                "--hostname",
            ],
        )
        // Everything after the image runs inside the container.
        .is_some_and(|i| is_image_ref(&rest[i])),
        "build" => walk_options(
            rest,
            &["--no-cache", "-q", "--quiet"],
            &[
                "-t",
                "--tag",
                "-f",
                "--file",
                "--build-arg",
                "--target",
                "--platform",
                "--label",
                "--format",
                "--network",
            ],
        )
        .is_some_and(|i| i + 1 == rest.len() && !escapes_tree(&rest[i])),
        "pull" | "push" | "tag" => !rest.is_empty() && rest.iter().all(|a| is_image_ref(a)),
        "images" | "ps" | "logs" | "stop" | "rm" | "rmi" => rest.iter().all(|a| {
            matches!(
                a.as_str(),
                "-a" | "--all" | "-q" | "--quiet" | "-f" | "--force"
            ) || is_image_ref(a)
        }),
        _ => false,
    }
}

pub(super) fn classify_segment(raw: &str, git_enabled: bool, podman_enabled: bool) -> ChainStep {
    let sandbox = || ChainStep::Sandbox(raw.to_string());
    let Some(mut argv) = parse_argv(raw) else {
        return sandbox();
    };
    if argv.is_empty() {
        return sandbox();
    }
    let prog = argv.remove(0);
    let host = match prog.as_str() {
        "cd" if argv.len() == 1 => return ChainStep::Cd(argv.remove(0)),
        "git" => git_enabled && git_args_allowed(&argv),
        "gh" => git_enabled && gh_args_allowed(&argv),
        "podman" => podman_enabled && podman_args_allowed(&argv),
        _ => false,
    };
    if host {
        ChainStep::HostExec { prog, args: argv }
    } else {
        sandbox()
    }
}

pub(super) fn has_host_step(steps: &[ChainStep]) -> bool {
    steps
        .iter()
        .any(|s| matches!(s, ChainStep::HostExec { .. }))
}

/// Forces the project's resource ceilings and network policy onto a classified podman command.
pub(super) fn confine_podman_args(
    args: &[String],
    limits: &PodmanLimits,
    net: NetMode,
) -> anyhow::Result<Vec<String>> {
    let mut out = args.to_vec();
    let Some(sub) = args.first() else {
        return Ok(out);
    };
    let offline = net == NetMode::None;
    let mut extra = Vec::new();
    match sub.as_str() {
        "run" | "create" => {
            extra.push(format!("--memory={}m", limits.max_memory_mb));
            extra.push(format!("--cpus={}", limits.max_cpus));
            extra.push(format!("--pids-limit={}", limits.max_pids));
        }
        "build" => extra.push(format!("--memory={}m", limits.max_memory_mb)),
        "pull" | "push" if offline => bail!("podman {sub} refused: net policy gives no network"),
        _ => return Ok(out),
    }
    if offline {
        extra.push("--network=none".to_string());
        extra.push("--pull=never".to_string());
    }
    // Directly after the subcommand, so they never land in the container's own command.
    out.splice(1..1, extra);
    Ok(out)
}

/// Command-scope git settings, inherited by every git that a host step spawns (including `gh`'s).
const GIT_FORCED_CONFIG: &[(&str, &str)] = &[
    ("core.hooksPath", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("safe.bareRepository", "explicit"),
    ("diff.ignoreSubmodules", "all"),
    ("submodule.recurse", "false"),
    ("status.submoduleSummary", "false"),
];

/// No hooks, prompts, pagers or editors, and only network transports.
pub(super) fn harden_host_env(cmd: &mut Command) {
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_CONFIG_PARAMETERS",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("LC_ALL", "C")
        .env("LANG", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GH_PAGER", "cat")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GIT_ALLOW_PROTOCOL", "https:ssh")
        .env("GIT_CONFIG_COUNT", GIT_FORCED_CONFIG.len().to_string());
    for (i, (key, value)) in GIT_FORCED_CONFIG.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
            .env(format!("GIT_CONFIG_VALUE_{i}"), value);
    }
}

/// Whether a repository-local config key (as listed by git) cannot make git run a program.
pub(super) fn is_inert_config_key(key: &str) -> bool {
    let Some((section, rest)) = key.split_once('.') else {
        return false;
    };
    let (name, subsection) = match rest.rsplit_once('.') {
        Some((_, name)) => (name, true),
        None => (rest, false),
    };
    let allowed: &[&str] = match (section, subsection) {
        // `hookspath` and `fsmonitor` are overridden by `GIT_FORCED_CONFIG`.
        ("core", false) => &[
            "repositoryformatversion",
            "filemode",
            "bare",
            "logallrefupdates",
            "ignorecase",
            "precomposeunicode",
            "symlinks",
            "autocrlf",
            "eol",
            "safecrlf",
            "quotepath",
            "untrackedcache",
            "sharedrepository",
            "hookspath",
            "fsmonitor",
        ],
        ("remote", true) => &[
            "url",
            "pushurl",
            "fetch",
            "push",
            "tagopt",
            "prune",
            "gh-resolved",
        ],
        ("remote", false) => &["pushdefault"],
        ("branch", true) => &[
            "remote",
            "merge",
            "rebase",
            "pushremote",
            "description",
            "vscode-merge-base",
            "gh-merge-base",
            "github-pr-owner-number",
        ],
        ("submodule", true) => &["url", "active"],
        ("user", false) => &["name", "email", "signingkey"],
        ("init", false) => &["defaultbranch"],
        ("pull", false) => &["rebase", "ff"],
        ("push", false) => &["default", "autosetupremote"],
        ("fetch", false) => &["prune"],
        ("merge", false) => &["ff", "conflictstyle"],
        ("commit", false) => &["gpgsign"],
        ("gc", false) => &["auto"],
        ("extensions", false) => &["worktreeconfig", "objectformat"],
        ("lfs", false) => &["repositoryformatversion"],
        _ => &[],
    };
    allowed.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_policy::GitPolicy;
    use crate::tools::WorkspaceGuard;
    use crate::tools::shell::{ShellArgs, run_shell};

    fn steps(cmd: &str, git: bool, podman: bool) -> Vec<ChainStep> {
        parse_chain(cmd)
            .expect("chain")
            .iter()
            .map(|s| classify_segment(&s.raw, git, podman))
            .collect()
    }

    fn host(prog: &str, args: &[&str]) -> ChainStep {
        ChainStep::HostExec {
            prog: prog.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
        }
    }

    #[test]
    fn chain_is_split_and_classified() {
        let cmd = "cd sub && git push origin main; ls -la";
        let ops: Vec<_> = parse_chain(cmd)
            .expect("chain")
            .iter()
            .map(|s| s.op)
            .collect();
        assert_eq!(ops, [ChainOp::Start, ChainOp::And, ChainOp::Seq]);
        assert_eq!(
            steps(cmd, true, false),
            [
                ChainStep::Cd("sub".into()),
                host("git", &["push", "origin", "main"]),
                ChainStep::Sandbox("ls -la".into()),
            ]
        );
    }

    #[test]
    fn quoted_separators_stay_in_one_argument() {
        assert_eq!(
            steps(r#"git commit -m "a; b && c""#, true, false),
            [host("git", &["commit", "-m", "a; b && c"])]
        );
    }

    #[test]
    fn unsplittable_input_is_rejected() {
        for cmd in [
            "",
            "   ",
            "echo 'open",
            "a &&",
            "a ;; b",
            "echo `x; git push`",
            "echo \"$(x; git push)\"",
            "cat <<EOF\ngit push\nEOF",
            "(cd sub; git push)",
            "false; exit 1; git push",
            "if true; then git push; fi",
            "ls # ; git push",
            "X=1; git push",
        ] {
            assert_eq!(parse_chain(cmd), None, "{cmd:?}");
        }
        assert!(parse_chain("git status;").is_some());
        assert!(parse_chain("ls 2>&1 || true").is_some());
    }

    #[test]
    fn dangerous_commands_stay_sandboxed() {
        for cmd in [
            "git -c core.sshCommand=evil fetch",
            "git -C nested status",
            "git --git-dir=x log",
            "git config alias.x id",
            "git x",
            "git push $(whoami)",
            "git status | cat",
            "git log > out",
            "git commit -m \"$HOME\"",
            "git submodule foreach id",
            "git rebase -x id main",
            "git rebase --exe=id main",
            "git push --exec=id origin",
            "git fetch --upload-p=id origin",
            "git log --output=out",
            "git diff --no-index a b",
            "git commit -F secret",
            "git add /etc/passwd",
            "git clone -c core.fsmonitor=id url",
            "gh api /user",
            "gh auth token",
            "gh alias set x id",
            "gh pr create --body-file key",
            "podman unshare id",
            "podman run --privileged alpine",
            "podman run --network host alpine",
            "podman run -v /:/h alpine",
            "podman run -e TOKEN alpine",
            "podman --runtime=./x run alpine",
            "podman build --volume=a:b .",
            "podman pull docker-archive:x.tar",
            "FOO=1 git status",
        ] {
            assert_eq!(
                classify_segment(cmd, true, true),
                ChainStep::Sandbox(cmd.into()),
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn host_routing_follows_the_enabled_policy() {
        assert_eq!(
            steps("gh pr list", true, false),
            [host("gh", &["pr", "list"])]
        );
        assert_eq!(
            steps("gh pr list", false, true),
            [ChainStep::Sandbox("gh pr list".into())]
        );
        assert_eq!(
            steps("podman build .", false, true),
            [host("podman", &["build", "."])]
        );
        assert!(!has_host_step(&steps("podman build .", true, false)));
        for cmd in [
            "git status",
            "git --version",
            "git push -u origin main",
            "git log origin/main..HEAD --oneline",
            "podman run --rm alpine ls /etc",
        ] {
            let step = classify_segment(cmd, true, true);
            assert!(matches!(step, ChainStep::HostExec { .. }), "{cmd:?}");
        }
    }

    #[test]
    fn podman_is_confined_to_limits_and_network_policy() {
        let args = ["run".to_string(), "alpine".to_string()];
        let limits = PodmanLimits::default();
        let out = confine_podman_args(&args, &limits, NetMode::None).expect("run");
        assert_eq!(out.last().map(String::as_str), Some("alpine"));
        assert!(out.contains(&"--network=none".to_string()), "{out:?}");
        assert!(out.contains(&"--memory=2048m".to_string()), "{out:?}");
        assert!(confine_podman_args(&["pull".into()], &limits, NetMode::None).is_err());
    }

    #[test]
    fn only_inert_repository_keys_are_accepted() {
        for key in ["core.bare", "remote.origin.url", "branch.a.b.merge"] {
            assert!(is_inert_config_key(key), "{key}");
        }
        for key in [
            "core.sshcommand",
            "alias.x",
            "filter.f.clean",
            "credential.helper",
            "include.path",
            "url.ext::sh.insteadof",
            "remote.origin.uploadpack",
        ] {
            assert!(!is_inert_config_key(key), "{key}");
        }
    }

    #[test]
    fn git_policy_is_capped_by_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let child = guard.scope().attenuate(dir.path());
        child.set_git_policy(GitPolicy::On);
        assert_eq!(child.git_policy(), GitPolicy::Off);
        guard.scope().set_git_policy(GitPolicy::On);
        assert_eq!(child.git_policy(), GitPolicy::On);
    }

    #[tokio::test]
    async fn live_chain_tracks_cwd_and_refuses_to_leave_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        guard.scope().set_git_policy(GitPolicy::On);
        let args = |command: &str| ShellArgs {
            command: command.into(),
            ..Default::default()
        };

        let out = run_shell(&guard, args("cd sub && git --version; echo ok"))
            .await
            .unwrap();
        assert!(out.contains("exit: code 0"), "{out}");
        assert!(out.contains("git version"), "{out}");
        assert!(out.contains("ok"), "{out}");

        let out = run_shell(&guard, args("cd .. && git --version"))
            .await
            .unwrap();
        assert!(out.contains("exit: code 1"), "{out}");
        assert!(out.contains("path escapes workspace root"), "{out}");
        assert!(!out.contains("git version"), "{out}");
    }
}
