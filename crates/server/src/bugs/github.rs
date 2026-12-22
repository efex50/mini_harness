//! Safe GitHub Issues synchronization via the `gh` CLI.
//!
//! Security contract (`AGENTS.md` §3):
//! - Never invokes a shell (`sh -c`); spawns `gh` directly with `--repo=<r>`, `--title=<t>`,
//!   and `--body-file -` via stdin so titles/bodies starting with `-` cannot inject flags.
//! - Scrubs sensitive provider/harness environment variables (`ANTHROPIC_*`, `CLAUDE_*`,
//!   `GEMINI_*`, `TG_*`, `MHT_*`) before spawning `gh` and enforces a strict 30s timeout.
//! - Issue bodies are rendered from a server-side template, double-redacted via
//!   `redact_secrets`, and have `/home/<user>` paths replaced with `~`.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::VecDeque;
use std::future::Future;
use std::io::ErrorKind;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use harness_core::fleet::redact::redact_secrets;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::store::BugStore;
use super::{Bug, BugOrigin, GhSync, validate_github_repo};

/// Maximum wall-clock duration allowed for a single `gh` subprocess invocation.
pub const GH_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum UTF-8 byte length of a GitHub issue title.
const MAX_GH_TITLE_BYTES: usize = 240;

/// Environment variable prefixes stripped from the `gh` child process.
const STRIPPED_ENV_PREFIXES: &[&str] = &["ANTHROPIC_", "CLAUDE_", "GEMINI_", "TG_", "MHT_"];

/// Boxed future type for object-safe async [`GhRunner`] trait methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Captured output from a `gh` CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl GhOutput {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// Abstraction over running the `gh` CLI so unit tests can inject [`FakeGhRunner`].
pub trait GhRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        args: &'a [String],
        stdin: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<GhOutput>>;
}

/// Production [`GhRunner`] backed by `tokio::process::Command::new("gh")`.
#[derive(Debug, Clone)]
pub struct RealGhRunner {
    gh_bin: String,
    timeout: Duration,
}

impl Default for RealGhRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl RealGhRunner {
    pub fn new() -> Self {
        Self {
            gh_bin: "gh".to_string(),
            timeout: GH_TIMEOUT,
        }
    }

    pub fn with_binary(mut self, bin: impl Into<String>) -> Self {
        self.gh_bin = bin.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl GhRunner for RealGhRunner {
    fn run<'a>(
        &'a self,
        args: &'a [String],
        stdin_body: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<GhOutput>> {
        Box::pin(async move {
            let mut cmd = Command::new(&self.gh_bin);
            cmd.args(args)
                .env("GH_PROMPT_DISABLED", "1")
                .env("GH_NO_UPDATE_NOTIFIER", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            if stdin_body.is_some() {
                cmd.stdin(Stdio::piped());
            } else {
                cmd.stdin(Stdio::null());
            }

            // Strip sensitive harness / LLM / Telegram env vars from child environment.
            for (key, _) in std::env::vars_os() {
                let key_str = key.to_string_lossy();
                if STRIPPED_ENV_PREFIXES
                    .iter()
                    .any(|prefix| key_str.starts_with(prefix))
                {
                    cmd.env_remove(&key);
                }
            }

            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    bail!("gh CLI not found in PATH (`{}`)", self.gh_bin);
                }
                Err(err) => {
                    return Err(err).with_context(|| format!("failed to spawn `{}`", self.gh_bin));
                }
            };

            if let Some(body) = stdin_body
                && let Some(mut stdin_pipe) = child.stdin.take()
            {
                let write_fut = async {
                    stdin_pipe.write_all(body.as_bytes()).await?;
                    stdin_pipe.shutdown().await?;
                    Ok::<(), std::io::Error>(())
                };
                match tokio::time::timeout(self.timeout, write_fut).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        let _ = child.kill().await;
                        return Err(err).context("failed to write stdin to gh");
                    }
                    Err(_) => {
                        let _ = child.kill().await;
                        bail!("gh stdin write timed out after {}s", self.timeout.as_secs());
                    }
                }
            }

            let output = match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
                Ok(res) => res.context("failed while waiting for gh subprocess")?,
                Err(_) => {
                    bail!("gh command timed out after {}s", self.timeout.as_secs());
                }
            };

            Ok(GhOutput {
                exit_code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
    }
}

/// Recorded invocation captured by [`FakeGhRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeGhCall {
    pub args: Vec<String>,
    pub stdin: Option<String>,
}

/// Deterministic in-memory [`GhRunner`] for unit tests.
pub struct FakeGhRunner {
    responses: Mutex<VecDeque<anyhow::Result<GhOutput>>>,
    calls: Mutex<Vec<FakeGhCall>>,
}

impl Default for FakeGhRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeGhRunner {
    pub fn new() -> Self {
        Self {
            responses: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Enqueues the next result to return from [`GhRunner::run`].
    pub fn push_response(&self, resp: anyhow::Result<GhOutput>) {
        let mut q = self
            .responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        q.push_back(resp);
    }

    /// Returns a snapshot of all calls received so far.
    pub fn calls(&self) -> Vec<FakeGhCall> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl GhRunner for FakeGhRunner {
    fn run<'a>(
        &'a self,
        args: &'a [String],
        stdin: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<GhOutput>> {
        let recorded = FakeGhCall {
            args: args.to_vec(),
            stdin: stdin.map(str::to_string),
        };
        {
            let mut calls = self
                .calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            calls.push(recorded);
        }
        let next = {
            let mut q = self
                .responses
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            q.pop_front()
        };
        Box::pin(async move {
            next.unwrap_or_else(|| Err(anyhow::anyhow!("FakeGhRunner had no queued response")))
        })
    }
}

/// Replaces `/home/<user>` segments with `~` so local usernames are not leaked to GitHub.
pub fn sanitize_home_paths(text: &str) -> String {
    const PREFIX: &str = "/home/";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < bytes.len() {
        if text[i..].starts_with(PREFIX) {
            let user_start = i + PREFIX.len();
            let mut user_end = user_start;
            while user_end < bytes.len()
                && (bytes[user_end].is_ascii_alphanumeric()
                    || matches!(bytes[user_end], b'.' | b'_' | b'-'))
            {
                user_end += 1;
            }
            if user_end > user_start {
                out.push('~');
                i = user_end;
                continue;
            }
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Formats a server-side GitHub issue body for `bug`: double-redacted, home-path-stripped,
/// and clearly marked as auto-reported.
pub fn format_issue_body(bug: &Bug) -> String {
    let clean_field = |s: &str| sanitize_home_paths(&redact_secrets(s));
    let title = clean_field(&bug.title);
    let component = clean_field(&bug.component);
    let reporter = clean_field(&bug.reporter);
    let repro = clean_field(&bug.repro);
    let excerpt = clean_field(&bug.error_excerpt).replace("```", "` ` `");

    let mut body = String::new();
    body.push_str("> **Auto-reported** by `mini_harness` bug tracker.\n\n");
    body.push_str("| Field | Value |\n");
    body.push_str("| --- | --- |\n");
    body.push_str(&format!("| Bug ID | `{}` |\n", clean_field(&bug.id)));
    body.push_str(&format!("| Kind | `{}` |\n", bug.kind.as_str()));
    body.push_str(&format!("| Severity | `{}` |\n", bug.severity.as_str()));
    body.push_str(&format!("| Component | `{component}` |\n"));
    body.push_str(&format!("| Reporter | `{reporter}` |\n"));
    body.push_str(&format!("| Occurrences | `{}` |\n", bug.occurrences));
    body.push_str(&format!(
        "| Fingerprint | `{}` |\n\n",
        clean_field(&bug.fingerprint)
    ));
    body.push_str(&format!("## Summary\n\n{title}\n\n"));

    if !repro.trim().is_empty() {
        body.push_str("## Reproduction\n\n");
        body.push_str(repro.trim());
        body.push_str("\n\n");
    }

    if !excerpt.trim().is_empty() {
        body.push_str("## Error Excerpt\n\n```text\n");
        body.push_str(excerpt.trim());
        body.push_str("\n```\n");
    }

    // Double-redact the complete assembled body as defense-in-depth.
    sanitize_home_paths(&redact_secrets(&body))
}

/// Parses a GitHub issue URL from `gh issue create` stdout, strictly matching
/// `^https://github\.com/<repo>/issues/(\d+)$`.
pub fn parse_issue_url(repo: &str, stdout: &str) -> anyhow::Result<(u64, String)> {
    if !validate_github_repo(repo) {
        bail!("invalid GitHub repo slug: `{repo}`");
    }
    let expected_prefix = format!("https://github.com/{repo}/issues/");
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if let Some(num_str) = line.strip_prefix(&expected_prefix)
            && !num_str.is_empty()
            && num_str.bytes().all(|b| b.is_ascii_digit())
            && let Ok(num) = num_str.parse::<u64>()
            && num > 0
        {
            return Ok((num, line.to_string()));
        }
    }
    bail!("could not parse GitHub issue URL for `{repo}` from gh output");
}

fn format_issue_title(bug: &Bug) -> String {
    let raw = format!("[{}] {}", bug.component, bug.title);
    let sanitized = sanitize_home_paths(&redact_secrets(&raw));
    let single_line: String = sanitized
        .chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let trimmed = single_line.trim();
    if trimmed.len() <= MAX_GH_TITLE_BYTES {
        return trimmed.to_string();
    }
    let mut end = MAX_GH_TITLE_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim().to_string()
}

/// Creates a GitHub issue for a pending `bug` and updates `store` with the resulting URL/number
/// or `GhSync::Failed` on error.
///
/// Returns `Ok(None)` for agent-origin bugs and when `bug` already has a linked `gh_issue_number`.
pub async fn sync_pending_bug(
    store: &BugStore,
    runner: &dyn GhRunner,
    repo: &str,
    bug: &Bug,
    now: u64,
) -> anyhow::Result<Option<(u64, String)>> {
    if !validate_github_repo(repo) {
        bail!("invalid GitHub repo slug: `{repo}`");
    }
    // Agent-written text may be private and never leaves the server on its own.
    if bug.origin == BugOrigin::Agent || bug.gh_issue_number.is_some() {
        return Ok(None);
    }

    let title = format_issue_title(bug);
    let body = format_issue_body(bug);
    let args = vec![
        "issue".to_string(),
        "create".to_string(),
        format!("--repo={repo}"),
        format!("--title={title}"),
        "--body-file".to_string(),
        "-".to_string(),
    ];

    let out = match runner.run(&args, Some(&body)).await {
        Ok(out) => out,
        Err(err) => {
            let msg = redact_secrets(&format!("{err:#}"));
            let _ = store.mark_gh_sync(&bug.id, GhSync::Failed, Some(&msg), now);
            return Err(err);
        }
    };

    if !out.success() {
        let stderr = redact_secrets(out.stderr.trim());
        let detail = format!("gh exit {:?}: {stderr}", out.exit_code);
        let _ = store.mark_gh_sync(&bug.id, GhSync::Failed, Some(&detail), now);
        bail!("gh issue create failed: {detail}");
    }

    let (num, url) = match parse_issue_url(repo, &out.stdout) {
        Ok(parsed) => parsed,
        Err(err) => {
            let msg = redact_secrets(&format!("{err:#}"));
            let _ = store.mark_gh_sync(&bug.id, GhSync::Failed, Some(&msg), now);
            return Err(err);
        }
    };

    store.set_gh_issue(&bug.id, num, &url, now)?;
    Ok(Some((num, url)))
}

/// Posts a double-redacted comment on an existing GitHub issue via `--body-file -` stdin.
pub async fn post_comment(
    runner: &dyn GhRunner,
    repo: &str,
    issue_number: u64,
    body: &str,
) -> anyhow::Result<()> {
    if !validate_github_repo(repo) {
        bail!("invalid GitHub repo slug: `{repo}`");
    }
    if issue_number == 0 {
        bail!("invalid GitHub issue number 0");
    }
    let clean = sanitize_home_paths(&redact_secrets(&redact_secrets(body)));
    let args = vec![
        "issue".to_string(),
        "comment".to_string(),
        issue_number.to_string(),
        format!("--repo={repo}"),
        "--body-file".to_string(),
        "-".to_string(),
    ];
    let out = runner.run(&args, Some(&clean)).await?;
    if !out.success() {
        let stderr = redact_secrets(out.stderr.trim());
        bail!(
            "gh issue comment failed (exit {:?}): {stderr}",
            out.exit_code
        );
    }
    Ok(())
}

/// Closes an existing GitHub issue, optionally posting a redacted closing comment first.
pub async fn close_issue(
    runner: &dyn GhRunner,
    repo: &str,
    issue_number: u64,
    comment: Option<&str>,
) -> anyhow::Result<()> {
    if !validate_github_repo(repo) {
        bail!("invalid GitHub repo slug: `{repo}`");
    }
    if issue_number == 0 {
        bail!("invalid GitHub issue number 0");
    }
    if let Some(c) = comment.filter(|s| !s.trim().is_empty()) {
        post_comment(runner, repo, issue_number, c).await?;
    }
    let args = vec![
        "issue".to_string(),
        "close".to_string(),
        issue_number.to_string(),
        format!("--repo={repo}"),
    ];
    let out = runner.run(&args, None).await?;
    if !out.success() {
        let stderr = redact_secrets(out.stderr.trim());
        bail!("gh issue close failed (exit {:?}): {stderr}", out.exit_code);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bugs::{BugKind, BugReportInput, Severity};

    fn sample_bug(store: &BugStore) -> Bug {
        store
            .report(
                BugReportInput {
                    kind: BugKind::Bug,
                    severity: Severity::High,
                    title: "Panic in parser for /home/efe/proj/data.json".into(),
                    component: "server/api".into(),
                    repro: "Open /home/alice/work/test.txt with token mht_secret1234567890".into(),
                    error_excerpt: "Bearer secret_bearer_tok\npath=/home/bob/x".into(),
                },
                "main-agent",
                1000,
            )
            .unwrap()
            .bug
    }

    #[test]
    fn body_double_redacts_secrets_and_strips_home_paths() {
        let store = BugStore::open_in_memory().unwrap();
        let mut bug = sample_bug(&store);
        // Inject raw secret directly into struct to verify format_issue_body itself redacts too.
        bug.error_excerpt
            .push_str("\nghp_rawsecret9999999999 /home/charlie/repo");

        let body = format_issue_body(&bug);
        assert!(body.contains("Auto-reported"));
        assert!(!body.contains("mht_secret"));
        assert!(!body.contains("secret_bearer_tok"));
        assert!(!body.contains("ghp_rawsecret"));
        assert!(!body.contains("/home/efe"));
        assert!(!body.contains("/home/alice"));
        assert!(!body.contains("/home/bob"));
        assert!(!body.contains("/home/charlie"));
        assert!(body.contains("~/proj/data.json"));
        assert!(body.contains("~/repo"));
    }

    #[test]
    fn parse_issue_url_matches_strictly() {
        let (n, u) = parse_issue_url(
            "efe/mini_harness",
            "https://github.com/efe/mini_harness/issues/77\n",
        )
        .unwrap();
        assert_eq!(n, 77);
        assert_eq!(u, "https://github.com/efe/mini_harness/issues/77");

        for bad in [
            "http://github.com/efe/mini_harness/issues/77",
            "https://github.com/other/mini_harness/issues/77",
            "https://github.com/efe/mini_harness/issues/0",
            "https://github.com/efe/mini_harness/issues/77/extra",
            "https://github.com/efe/mini_harness/issues/77?x=1",
            "https://github.com/efe/mini_harness/pull/77",
            "not a url",
        ] {
            assert!(
                parse_issue_url("efe/mini_harness", bad).is_err(),
                "should reject: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn sync_pending_bug_creates_issue_and_updates_store() {
        let store = BugStore::open_in_memory().unwrap();
        let bug = sample_bug(&store);
        let runner = FakeGhRunner::new();
        runner.push_response(Ok(GhOutput {
            exit_code: Some(0),
            stdout: "https://github.com/efe/mini_harness/issues/123\n".into(),
            stderr: String::new(),
        }));

        let res = sync_pending_bug(&store, &runner, "efe/mini_harness", &bug, 2000)
            .await
            .unwrap();
        assert_eq!(
            res,
            Some((
                123,
                "https://github.com/efe/mini_harness/issues/123".to_string()
            ))
        );

        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args[0], "issue");
        assert_eq!(calls[0].args[1], "create");
        assert_eq!(calls[0].args[2], "--repo=efe/mini_harness");
        assert!(calls[0].args[3].starts_with("--title=[server/api] "));
        assert_eq!(calls[0].args[4], "--body-file");
        assert_eq!(calls[0].args[5], "-");
        assert!(
            calls[0]
                .stdin
                .as_deref()
                .is_some_and(|b| b.contains("Auto-reported"))
        );

        let stored = store.get(&bug.id).unwrap().unwrap();
        assert_eq!(stored.gh_sync, GhSync::Done);
        assert_eq!(stored.gh_issue_number, Some(123));
        assert_eq!(
            stored.gh_issue_url.as_deref(),
            Some("https://github.com/efe/mini_harness/issues/123")
        );
    }

    #[tokio::test]
    async fn agent_origin_is_never_synced() {
        let store = BugStore::open_in_memory().unwrap();
        let bug = store
            .report_agent("Private thing", "user text", "project:a", 1)
            .unwrap()
            .bug;
        let runner = FakeGhRunner::new();
        let res = sync_pending_bug(&store, &runner, "efe/mini_harness", &bug, 2)
            .await
            .unwrap();
        assert!(res.is_none());
        assert!(runner.calls().is_empty());
        assert!(store.pending_gh_sync(10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_gh_marks_failed_gracefully() {
        let store = BugStore::open_in_memory().unwrap();
        let bug = sample_bug(&store);
        let runner = FakeGhRunner::new();
        runner.push_response(Err(anyhow::anyhow!("gh CLI not found in PATH (`gh`)")));

        let err = sync_pending_bug(&store, &runner, "efe/mini_harness", &bug, 2000).await;
        assert!(err.is_err());

        let stored = store.get(&bug.id).unwrap().unwrap();
        assert_eq!(stored.gh_sync, GhSync::Failed);
        assert!(stored.gh_issue_number.is_none());
    }

    #[tokio::test]
    async fn post_comment_and_close_issue() {
        let runner = FakeGhRunner::new();
        runner.push_response(Ok(GhOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }));
        runner.push_response(Ok(GhOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }));

        close_issue(
            &runner,
            "efe/mini_harness",
            55,
            Some("Fixed at /home/efe/src with token mht_leak999999999"),
        )
        .await
        .unwrap();

        let calls = runner.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].args,
            vec![
                "issue",
                "comment",
                "55",
                "--repo=efe/mini_harness",
                "--body-file",
                "-",
            ]
        );
        let comment_stdin = calls[0].stdin.as_deref().unwrap();
        assert!(!comment_stdin.contains("mht_leak"));
        assert!(!comment_stdin.contains("/home/efe"));
        assert!(comment_stdin.contains("~/src"));

        assert_eq!(
            calls[1].args,
            vec!["issue", "close", "55", "--repo=efe/mini_harness"]
        );
        assert!(calls[1].stdin.is_none());
    }
}
