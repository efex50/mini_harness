//! R4: consent, indicator and notifications for remote desktop access. The worker alone decides.
//!
//! The `--desktop-consent-cmd` hook runs through the system shell. Request details are passed only
//! as `MH_*` environment variables, never interpolated into the command line:
//! * `MH_CONSENT_EVENT=request`: exit 0 allows, anything else (or no answer in 30 s) denies.
//! * `MH_CONSENT_EVENT=session_start`: may keep running as an on-screen indicator; it is killed
//!   when the session ends. Exiting with status [`END_SESSION_EXIT_CODE`] ends the session.
//! * `MH_CONSENT_EVENT=session_end`: notification, with `MH_DURATION_SECS`.

use std::process::Stdio;
use std::time::Duration;

use harness_core::fleet::proto::CONSENT_TIMEOUT_SECS;
use harness_core::kvkk::KvkkPolicy;
use tokio::process::{Child, Command};

pub use harness_core::fleet::proto::{DESKTOP_PORTS, is_desktop_port};

pub const END_SESSION_EXIT_CODE: i32 = 10;

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub requester: String,
    pub tunnel_id: String,
    pub port: u16,
    pub recording: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentDecision {
    Approved,
    /// Allowed by the local `--allow-unattended-desktop` flag.
    Unattended,
    Denied,
    Timeout,
}

impl ConsentDecision {
    pub fn allows(self) -> bool {
        matches!(self, Self::Approved | Self::Unattended)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Unattended => "unattended",
            Self::Denied => "denied",
            Self::Timeout => "timeout",
        }
    }
}

/// Strips control characters so a requester name cannot forge terminal output.
pub fn sanitize_requester(raw: &str) -> String {
    let clean: String = raw.chars().filter(|c| !c.is_control()).take(128).collect();
    if clean.trim().is_empty() {
        "unknown".to_string()
    } else {
        clean
    }
}

pub struct DesktopConsentGate {
    allow_unattended: bool,
    consent_cmd: Option<String>,
    policy: KvkkPolicy,
    timeout: Duration,
    /// One terminal prompt at a time.
    prompt_lock: tokio::sync::Mutex<()>,
}

impl DesktopConsentGate {
    pub fn new(allow_unattended: bool, consent_cmd: Option<String>, policy: KvkkPolicy) -> Self {
        Self {
            allow_unattended,
            consent_cmd: consent_cmd.filter(|c| !c.trim().is_empty()),
            policy,
            timeout: Duration::from_secs(CONSENT_TIMEOUT_SECS),
            prompt_lock: tokio::sync::Mutex::new(()),
        }
    }

    #[cfg(test)]
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn policy(&self) -> &KvkkPolicy {
        &self.policy
    }

    fn hook(&self, event: &str, info: &SessionInfo, duration: Option<Duration>) -> Option<Command> {
        let script = self.consent_cmd.as_deref()?;
        let (shell, flag) = if cfg!(windows) {
            ("cmd", "/C")
        } else {
            ("sh", "-c")
        };
        let mut cmd = Command::new(shell);
        cmd.arg(flag)
            .arg(script)
            .env("MH_CONSENT_EVENT", event)
            .env("MH_REQUESTER", &info.requester)
            .env("MH_TUNNEL_ID", &info.tunnel_id)
            .env("MH_PORT", info.port.to_string())
            .env("MH_RECORDING", if info.recording { "1" } else { "0" })
            .env("MH_DISCLOSURE", &self.policy.disclosure_notice)
            .env_remove("MINI_HARNESS_WORKER_TOKEN")
            .env_remove("MINI_HARNESS_ACTIVATION_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        if let Some(d) = duration {
            cmd.env("MH_DURATION_SECS", d.as_secs().to_string());
        }
        Some(cmd)
    }

    /// Asks for permission. Anything other than an explicit yes denies.
    pub async fn request(&self, info: &SessionInfo) -> ConsentDecision {
        if self.allow_unattended {
            return ConsentDecision::Unattended;
        }
        if let Some(mut cmd) = self.hook("request", info, None) {
            return match tokio::time::timeout(self.timeout, cmd.status()).await {
                Ok(Ok(status)) if status.success() => ConsentDecision::Approved,
                Ok(_) => ConsentDecision::Denied,
                Err(_) => ConsentDecision::Timeout,
            };
        }
        let _one_at_a_time = self.prompt_lock.lock().await;
        let prompt = format!(
            "\n[worker] REMOTE DESKTOP REQUEST from `{}` (port {}{})\n{}\nAllow? [y/N] ",
            info.requester,
            info.port,
            if info.recording {
                ", SESSION WILL BE RECORDED"
            } else {
                ""
            },
            self.policy.disclosure_notice,
        );
        let timeout = self.timeout;
        tokio::task::spawn_blocking(move || terminal_prompt(&prompt, timeout))
            .await
            .unwrap_or(ConsentDecision::Denied)
    }

    /// Announces the session and returns the indicator process, if a hook is configured.
    pub fn session_started(&self, info: &SessionInfo) -> Option<Child> {
        eprintln!(
            "[worker] REMOTE DESKTOP ACTIVE: `{}` is connected to port {}",
            info.requester, info.port
        );
        self.hook("session_start", info, None)?.spawn().ok()
    }

    pub async fn session_ended(&self, info: &SessionInfo, duration: Duration) {
        eprintln!(
            "[worker] remote desktop session of `{}` ended after {}s",
            info.requester,
            duration.as_secs()
        );
        if let Some(mut cmd) = self.hook("session_end", info, Some(duration)) {
            let _ = tokio::time::timeout(Duration::from_secs(10), cmd.status()).await;
        }
    }
}

/// Interactive fallback; denies when there is no terminal (service/headless).
#[cfg(unix)]
fn terminal_prompt(prompt: &str, timeout: Duration) -> ConsentDecision {
    use std::io::{BufRead, IsTerminal, Write};
    // Unit tests must never block on the developer's terminal.
    if cfg!(test) || !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        eprintln!(
            "[worker] desktop access denied: no terminal to ask the user (fix: set \
             --desktop-consent-cmd, or --allow-unattended-desktop on unattended machines)"
        );
        return ConsentDecision::Denied;
    }
    // Discard type-ahead so an earlier keystroke cannot answer this prompt.
    // SAFETY: plain libc calls on the process's stdin descriptor.
    unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: `fd` is one valid pollfd for the duration of the call.
    if unsafe { libc::poll(&mut fd, 1, millis) } <= 0 {
        eprintln!("\n[worker] no answer: denied");
        return ConsentDecision::Timeout;
    }
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return ConsentDecision::Denied;
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" | "e" | "evet" => ConsentDecision::Approved,
        _ => ConsentDecision::Denied,
    }
}

#[cfg(not(unix))]
fn terminal_prompt(_prompt: &str, _timeout: Duration) -> ConsentDecision {
    ConsentDecision::Denied
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn info() -> SessionInfo {
        SessionInfo {
            requester: "it-admin".into(),
            tunnel_id: "tn-1".into(),
            port: 5900,
            recording: false,
        }
    }

    fn gate(unattended: bool, cmd: Option<&str>) -> DesktopConsentGate {
        DesktopConsentGate::new(unattended, cmd.map(String::from), KvkkPolicy::default())
    }

    #[tokio::test]
    async fn denies_without_consent_and_allows_with_it() {
        assert_eq!(
            gate(false, None).request(&info()).await,
            ConsentDecision::Denied
        );
        assert_eq!(
            gate(false, Some("exit 1")).request(&info()).await,
            ConsentDecision::Denied
        );
        let check = r#"test "$MH_CONSENT_EVENT" = request && test "$MH_REQUESTER" = it-admin && test -n "$MH_DISCLOSURE""#;
        assert_eq!(
            gate(false, Some(check)).request(&info()).await,
            ConsentDecision::Approved
        );
        let slow = gate(false, Some("sleep 5")).with_timeout(Duration::from_millis(50));
        assert_eq!(slow.request(&info()).await, ConsentDecision::Timeout);
    }

    #[tokio::test]
    async fn unattended_opt_in_skips_the_prompt() {
        let decision = gate(true, Some("exit 1")).request(&info()).await;
        assert_eq!(decision, ConsentDecision::Unattended);
        assert!(decision.allows());
    }

    #[test]
    fn requester_is_sanitized() {
        assert_eq!(sanitize_requester("a\x1b[2J\nb"), "a[2Jb");
        assert_eq!(sanitize_requester("  "), "unknown");
    }
}
