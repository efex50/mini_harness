//! Pure, zero-IO policy checks governing automatic bug-fix eligibility and protected paths.
//!
//! Security contract (`AGENTS.md` §3):
//! - `Limitation` reports are never auto-fixed (may imply relaxing security/sandbox boundaries).
//! - At most [`MAX_AUTOFIX_ATTEMPTS`] automatic attempts per bug fingerprint, with a minimum
//!   [`AUTOFIX_COOLDOWN_SECS`] cooldown between attempts.
//! - Security-critical paths (redaction, tokens, pairing, identity, accounts, RBAC/TOTP/OIDC,
//!   `WorkspaceGuard`, scope, shell, bwrap, `subagent_broker`, `telegram/auth`, `bugs/`,
//!   `AGENTS.md`, `Cargo.lock`) are hard-denied for auto-fix diffs and components.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use super::{Bug, BugKind, BugOrigin, BugStatus, BugsConfig};

/// Maximum automatic fix attempts permitted per bug fingerprint before requiring human review.
pub const MAX_AUTOFIX_ATTEMPTS: u32 = 2;

/// Minimum cooldown between consecutive automatic fix attempts (30 minutes).
pub const AUTOFIX_COOLDOWN_SECS: u64 = 30 * 60;

/// Case-insensitive path patterns that an auto-fix diff may never touch.
pub const PROTECTED_PATH_PATTERNS: &[&str] = &[
    "fleet/redact",
    "fleet/tokens",
    "fleet/pairing",
    "fleet/identity",
    "accounts/",
    "admin/rbac",
    "admin/totp",
    "admin/oidc",
    "workspaceguard",
    "workspace_guard",
    "scope",
    "shell",
    "bwrap",
    "subagent_broker",
    "telegram/auth",
    "bugs/",
    "agents.md",
    "cargo.lock",
];

/// Normalizes a path or component string for case-insensitive matching (`\` -> `/`, trims
/// leading `./` and `/`).
fn normalize_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut trimmed = replaced.as_str();
    loop {
        if let Some(rest) = trimmed.strip_prefix("./") {
            trimmed = rest;
        } else if let Some(rest) = trimmed.strip_prefix('/') {
            trimmed = rest;
        } else {
            break;
        }
    }
    trimmed.to_ascii_lowercase()
}

fn path_is_protected(raw: &str) -> bool {
    let norm = normalize_path(raw);
    if norm.is_empty() {
        return false;
    }
    for pattern in PROTECTED_PATH_PATTERNS {
        if let Some(dir_name) = pattern.strip_suffix('/') {
            if norm == dir_name
                || norm.starts_with(pattern)
                || norm.ends_with(&format!("/{dir_name}"))
                || norm.contains(&format!("/{pattern}"))
            {
                return true;
            }
        } else if norm.contains(pattern) {
            return true;
        }
    }
    false
}

/// Returns `true` when a bug's declared `component` refers to a security-protected subsystem.
pub fn is_protected_component(component: &str) -> bool {
    let norm = normalize_path(component);
    if norm.is_empty() {
        return false;
    }
    if path_is_protected(&norm) {
        return true;
    }
    // Also catch short component names such as "redact", "tokens", "pairing", "identity",
    // "rbac", "totp", "oidc", "auth", "acl".
    const PROTECTED_COMPONENT_SEGMENTS: &[&str] = &[
        "redact",
        "tokens",
        "pairing",
        "identity",
        "accounts",
        "rbac",
        "totp",
        "oidc",
        "workspaceguard",
        "workspace_guard",
        "scope",
        "shell",
        "bwrap",
        "subagent_broker",
        "auth",
        "acl",
        "bugs",
    ];
    norm.split(['/', ':', '.', '-'])
        .any(|seg| PROTECTED_COMPONENT_SEGMENTS.contains(&seg))
}

/// Inspects a list of modified file paths from a candidate fix diff.
///
/// Returns `Some(path)` with the first offending path if any path touches a protected area, or
/// `None` if all paths are outside the security deny list.
pub fn touches_protected_path(paths: &[String]) -> Option<String> {
    paths.iter().find(|p| path_is_protected(p)).cloned()
}

/// Pure eligibility gate deciding whether `bug` may be picked up for an automatic fix attempt.
///
/// Enforces:
/// - `cfg.enabled && cfg.auto_fix`
/// - `!busy` (at most one active fix at a time)
/// - `bug.origin != BugOrigin::Agent` (whatever triage says)
/// - `bug.kind == BugKind::Bug` (`Limitation` is always rejected)
/// - `bug.status == BugStatus::Open`
/// - `bug.attempts < MAX_AUTOFIX_ATTEMPTS` (strictly `< 2`)
/// - `now - bug.last_attempt_at >= AUTOFIX_COOLDOWN_SECS` (`>= 30 min`)
/// - `!is_protected_component(&bug.component)`
pub fn is_eligible_for_autofix(
    bug: &Bug,
    cfg: &BugsConfig,
    now: u64,
    busy: bool,
) -> Result<(), &'static str> {
    if !cfg.enabled {
        return Err("bugs_disabled");
    }
    if !cfg.auto_fix {
        return Err("auto_fix_disabled");
    }
    if busy {
        return Err("autofix_busy");
    }
    if bug.origin == BugOrigin::Agent {
        return Err("agent_origin");
    }
    if bug.kind != BugKind::Bug {
        return Err("not_a_bug");
    }
    if bug.status != BugStatus::Open {
        return Err("not_open");
    }
    if bug.attempts >= MAX_AUTOFIX_ATTEMPTS {
        return Err("max_attempts_reached");
    }
    if let Some(last) = bug.last_attempt_at
        && now.saturating_sub(last) < AUTOFIX_COOLDOWN_SECS
    {
        return Err("cooldown_active");
    }
    if is_protected_component(&bug.component) {
        return Err("protected_component");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bugs::{GhSync, Severity, Triage};

    fn sample_bug() -> Bug {
        Bug {
            id: "bug_test01".into(),
            fingerprint: "deadbeef".into(),
            kind: BugKind::Bug,
            severity: Severity::Medium,
            status: BugStatus::Open,
            title: "Telegram markdown chunk splits multibyte emoji".into(),
            component: "telegram/render".into(),
            repro: "Send emoji string".into(),
            error_excerpt: "byte index not char boundary".into(),
            reporter: "main-agent".into(),
            occurrences: 1,
            attempts: 0,
            last_attempt_at: None,
            last_seen_at: 1000,
            gh_sync: GhSync::Pending,
            gh_issue_number: None,
            gh_issue_url: None,
            fix_handoff_id: None,
            closed_reason: None,
            created_at: 1000,
            updated_at: 1000,
            origin: BugOrigin::Main,
            triage: Triage::Skipped,
            triage_attempts: 0,
            duplicate_of: None,
            raw_title: String::new(),
            raw_detail: String::new(),
        }
    }

    #[test]
    fn agent_origin_is_never_eligible() {
        let mut bug = sample_bug();
        bug.origin = BugOrigin::Agent;
        bug.triage = Triage::Done;
        assert_eq!(
            is_eligible_for_autofix(&bug, &enabled_cfg(), 5000, false),
            Err("agent_origin")
        );
    }

    fn enabled_cfg() -> BugsConfig {
        BugsConfig {
            enabled: true,
            github_repo: Some("owner/repo".into()),
            auto_fix: true,
            auto_deploy: false,
        }
    }

    #[test]
    fn eligible_bug_passes() {
        let bug = sample_bug();
        let cfg = enabled_cfg();
        assert_eq!(is_eligible_for_autofix(&bug, &cfg, 5000, false), Ok(()));
    }

    #[test]
    fn rejects_disabled_and_busy() {
        let bug = sample_bug();
        let mut cfg = enabled_cfg();
        cfg.enabled = false;
        assert_eq!(
            is_eligible_for_autofix(&bug, &cfg, 5000, false),
            Err("bugs_disabled")
        );

        cfg.enabled = true;
        cfg.auto_fix = false;
        assert_eq!(
            is_eligible_for_autofix(&bug, &cfg, 5000, false),
            Err("auto_fix_disabled")
        );

        cfg.auto_fix = true;
        assert_eq!(
            is_eligible_for_autofix(&bug, &cfg, 5000, true),
            Err("autofix_busy")
        );
    }

    #[test]
    fn rejects_limitation_and_non_open_status() {
        let cfg = enabled_cfg();
        let mut bug = sample_bug();
        bug.kind = BugKind::Limitation;
        assert_eq!(
            is_eligible_for_autofix(&bug, &cfg, 5000, false),
            Err("not_a_bug")
        );

        bug.kind = BugKind::Bug;
        for st in [
            BugStatus::Fixing,
            BugStatus::Fixed,
            BugStatus::Wontfix,
            BugStatus::NeedsHuman,
        ] {
            bug.status = st;
            assert_eq!(
                is_eligible_for_autofix(&bug, &cfg, 5000, false),
                Err("not_open")
            );
        }
    }

    #[test]
    fn enforces_max_attempts_and_cooldown() {
        let cfg = enabled_cfg();
        let mut bug = sample_bug();
        bug.attempts = 1;
        bug.last_attempt_at = Some(1000);
        // 1799s < 1800s -> cooldown active
        assert_eq!(
            is_eligible_for_autofix(&bug, &cfg, 2799, false),
            Err("cooldown_active")
        );
        // 1800s == 30min -> allowed for attempt #2
        assert_eq!(is_eligible_for_autofix(&bug, &cfg, 2800, false), Ok(()));

        // attempts == 2 -> hard cap reached
        bug.attempts = 2;
        assert_eq!(
            is_eligible_for_autofix(&bug, &cfg, 99_999, false),
            Err("max_attempts_reached")
        );
    }

    #[test]
    fn rejects_protected_components() {
        let cfg = enabled_cfg();
        for comp in [
            "accounts",
            "fleet/tokens",
            "fleet/redact",
            "telegram/auth",
            "bugs",
            "bwrap",
            "subagent_broker",
            "admin/rbac",
            "WorkspaceGuard",
        ] {
            let mut bug = sample_bug();
            bug.component = comp.into();
            assert_eq!(
                is_eligible_for_autofix(&bug, &cfg, 5000, false),
                Err("protected_component"),
                "component `{comp}` should be protected"
            );
        }
    }

    #[test]
    fn touches_protected_path_detects_all_deny_list_entries() {
        let denied = [
            "crates/harness-core/src/fleet/redact.rs",
            "crates/server/src/fleet/tokens/mod.rs",
            "crates/server/src/fleet/pairing.rs",
            "crates/harness-core/src/fleet/identity.rs",
            "crates/harness-agent/src/accounts/router.rs",
            "crates/server/src/admin/rbac.rs",
            "crates/server/src/admin/totp.rs",
            "crates/server/src/admin/oidc.rs",
            "crates/harness-core/src/WorkspaceGuard.rs",
            "crates/harness-agent/src/tools/scope.rs",
            "crates/harness-core/src/tools/shell.rs",
            "crates/harness-core/src/bwrap.rs",
            "crates/harness-agent/src/tools/subagent_broker.rs",
            "crates/server/src/telegram/auth.rs",
            "crates/server/src/bugs/policy.rs",
            "AGENTS.md",
            "./Cargo.lock",
        ];
        for path in denied {
            assert_eq!(
                touches_protected_path(&[path.to_string()]),
                Some(path.to_string()),
                "expected `{path}` to be denied"
            );
        }

        let allowed = vec![
            "crates/server/src/telegram/render.rs".to_string(),
            "crates/client/src/repl/mod.rs".to_string(),
            "crates/workflow-core/src/direct.rs".to_string(),
        ];
        assert_eq!(touches_protected_path(&allowed), None);
    }
}
