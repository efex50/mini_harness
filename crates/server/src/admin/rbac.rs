//! Central permission table for the admin HTTP API: `(method, path)` -> minimum [`AdminLevel`].

use crate::admin::groups::GroupBinding;
use crate::fleet::tokens::AdminLevel;

/// Bindings that name any of the caller's `subjects`.
pub fn bindings_for<'a>(
    bindings: &'a [GroupBinding],
    subjects: &'a [String],
) -> impl Iterator<Item = &'a GroupBinding> {
    bindings
        .iter()
        .filter(move |b| subjects.contains(&b.subject))
}

/// Highest role `subject`'s bindings grant on a worker carrying `admin_tags`. A binding needs
/// *all* of its scope tags; an empty scope grants nothing. `admin_tags` must be server-side
/// admin tags only: worker self-reported tags never grant scope (R10).
pub fn scope_role(
    bindings: &[GroupBinding],
    subjects: &[String],
    admin_tags: &[String],
) -> Option<AdminLevel> {
    bindings_for(bindings, subjects)
        .filter(|b| !b.scope_tags.is_empty() && b.scope_tags.iter().all(|t| admin_tags.contains(t)))
        .map(|b| b.role)
        .max()
}

/// Whether `subject` has any scoped access to a worker with these admin tags.
pub fn authorize_worker_scope(
    bindings: &[GroupBinding],
    subject: &str,
    worker_admin_tags: &[String],
) -> bool {
    scope_role(bindings, &[subject.to_string()], worker_admin_tags).is_some()
}

/// Anti-escalation: changing a worker's admin tags needs `admin` on both the old and the new
/// tag set.
pub fn may_retag(
    bindings: &[GroupBinding],
    subjects: &[String],
    old_tags: &[String],
    new_tags: &[String],
) -> bool {
    [old_tags, new_tags]
        .iter()
        .all(|tags| scope_role(bindings, subjects, tags) == Some(AdminLevel::Admin))
}

/// How a request from a group-bound (scoped) principal is treated. Anything not listed is
/// denied, so new routes are never accidentally global for scoped users.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRule<'a> {
    /// No worker data involved.
    Open,
    /// The caller must hold the route's level on this worker.
    Worker(&'a str),
    /// Same, with the worker id in the JSON body field.
    BodyWorker(&'static str),
    /// `POST /api/files/copy`: both ends.
    CopyBoth,
    /// The handler filters its results / targets by scope.
    Filtered,
    /// Every worker of this bulk exec must be in scope.
    Bulk(&'a str),
    Deny,
}

pub fn scope_rule<'a>(method: &str, path: &'a str) -> ScopeRule<'a> {
    let Some(rest) = path.strip_prefix("/api/") else {
        return ScopeRule::Deny;
    };
    let segs: Vec<&'a str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    match (method, segs.as_slice()) {
        ("GET", ["session"]) | ("POST", ["login" | "logout" | "reauth"]) => ScopeRule::Open,
        ("GET", ["totp", "status"]) | ("POST", ["totp", "enroll" | "confirm" | "disable"]) => {
            ScopeRule::Open
        }
        ("GET", ["runbooks"] | ["runbooks", _]) => ScopeRule::Open,
        ("GET", ["workers"] | ["inventory"] | ["usage"] | ["device-owners"]) => ScopeRule::Filtered,
        ("POST", ["exec"] | ["runbooks", _, "run"]) => ScopeRule::Filtered,
        ("GET", ["workers", "install-command"]) => ScopeRule::Deny,
        (_, ["workers", id, ..]) => ScopeRule::Worker(id),
        ("POST", ["tunnels"] | ["tunnels", "vnc" | "rdp"]) => ScopeRule::BodyWorker("worker"),
        ("POST", ["device-owners"]) => ScopeRule::BodyWorker("worker_id"),
        ("POST", ["files", "copy"]) => ScopeRule::CopyBoth,
        ("GET", ["exec", id] | ["exec", id, "stream"]) | ("POST", ["exec", id, "cancel"]) => {
            ScopeRule::Bulk(id)
        }
        (_, ["pairings", ..] | ["accounts", ..]) | ("GET" | "POST", ["enroll"]) => ScopeRule::Deny,
        _ => ScopeRule::Deny,
    }
}

/// Minimum admin level required for `method` + `path`.
///
/// Known read routes (and the fleet/agent SSE streams) need `viewer`; agent prompt/cancel/reset/approve,
/// remote task approval listing/resolution (`GET /api/approvals`, `POST /api/approvals/:id`),
/// connection disconnect, worker tag/notes editing, worker lifecycle control, and the worker console
/// (`GET /api/workers/:id/stream` and `POST /api/workers/:id/prompt|exec|cancel`) need `operator`;
/// everything else (token management, worker forgetting, and any unknown route, whatever the method)
/// requires `admin` so a new route is never under-protected.
pub fn required_level(method: &str, path: &str) -> AdminLevel {
    let segs: Vec<&str> = path
        .trim_start_matches("/api/")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    match (method, segs.as_slice()) {
        // Explicit allowlist of known read routes.
        ("GET" | "HEAD" | "OPTIONS", _) if path == "/" => AdminLevel::Viewer,
        (
            "GET" | "HEAD" | "OPTIONS",
            [
                "session" | "overview" | "connections" | "tokens" | "audit" | "events" | "workers"
                | "tasks" | "runbooks" | "stats" | "settings" | "inventory" | "usage"
                | "device-owners",
            ]
            | ["tokens", "presets"]
            | ["totp", "status"]
            | ["tasks", _]
            | ["runbooks", _]
            | ["agent", "config" | "stream"],
        ) if path.starts_with("/api/") => AdminLevel::Viewer,
        ("POST", ["logout"] | ["reauth"] | ["totp", "enroll" | "confirm" | "disable"]) => {
            AdminLevel::Viewer
        }
        ("DELETE", ["totp", _]) => AdminLevel::Admin,
        ("POST", ["agent", "prompt" | "cancel" | "reset" | "approve"]) => AdminLevel::Operator,
        ("POST", ["connections", _, "disconnect"]) => AdminLevel::Operator,
        // Worker inventory: tag/notes editing and lifecycle actions are operator; shutdown and
        // restart are additionally gated to admin in the handler (action is in the body).
        // Forgetting a worker is admin.
        ("PATCH", ["workers", _, "config"]) => AdminLevel::Admin,
        ("PATCH", ["workers", _]) => AdminLevel::Operator,
        ("GET", ["workers", "install-command"]) => AdminLevel::Admin,
        (
            "GET" | "HEAD" | "OPTIONS",
            [
                "workers",
                _,
                "stream" | "logs" | "processes" | "sessions" | "files",
            ]
            | ["workers", _, "files", "download"]
            | ["workers", _, "sessions", _]
            | ["tasks", _, "output"],
        ) if path.starts_with("/api/") => AdminLevel::Operator,
        ("GET" | "HEAD" | "OPTIONS", ["exec"] | ["exec", _] | ["exec", _, "stream"])
            if path.starts_with("/api/") =>
        {
            AdminLevel::Operator
        }
        ("POST", ["workers", _, "control" | "prompt" | "exec" | "cancel"]) => AdminLevel::Operator,
        ("POST", ["workers", _, "sessions", _, "resume" | "terminate"]) => AdminLevel::Operator,
        ("POST", ["workers", _, "processes", "kill"]) => AdminLevel::Operator,
        ("POST", ["exec"] | ["exec", _, "cancel"]) => AdminLevel::Operator,
        ("POST", ["tasks", _, "rerun"]) => AdminLevel::Operator,
        ("POST", ["runbooks", _, "run"]) => AdminLevel::Operator,
        ("GET" | "HEAD" | "OPTIONS", ["approvals"]) if path.starts_with("/api/") => {
            AdminLevel::Operator
        }
        ("POST", ["approvals", _]) => AdminLevel::Operator,
        // R8: jobs run commands, so even listing them is operator.
        ("GET", ["jobs"]) | ("POST", ["jobs"]) | ("DELETE", ["jobs", _]) => AdminLevel::Operator,
        ("POST", ["workers", _, "inventory"]) => AdminLevel::Operator,
        // R1: raw tunnels are operator (desktop ports are raised to admin in the handler); the
        // browser VNC/RDP tickets fall through to admin.
        ("GET", ["tunnels"]) | ("POST", ["tunnels"]) | ("DELETE", ["tunnels", _]) => {
            AdminLevel::Operator
        }
        ("DELETE", ["workers", _]) => AdminLevel::Admin,
        ("POST", ["workers", _, "leases"]) | ("DELETE", ["workers", _, "leases", _]) => {
            AdminLevel::Admin
        }
        ("GET" | "POST", ["enroll"]) => AdminLevel::Admin,
        (_, ["pairings", ..]) => AdminLevel::Admin,
        ("POST", ["workers", _, "approve" | "reject"]) => AdminLevel::Admin,
        (
            "POST",
            [
                "workers",
                _,
                "freeze" | "unfreeze" | "revoke" | "reactivate",
            ],
        ) => AdminLevel::Admin,
        ("POST", ["workers", _, "shell", "ticket"]) => AdminLevel::Admin,
        ("POST", ["workers", _, "files", "upload"]) => AdminLevel::Admin,
        ("POST", ["files", "copy"]) => AdminLevel::Admin,
        ("GET", ["workers", _, "shell"]) => AdminLevel::Admin,
        ("GET" | "HEAD" | "OPTIONS", ["workers", _, "shells"]) => AdminLevel::Admin,
        ("GET" | "HEAD" | "OPTIONS", ["recordings"] | ["recordings", _]) => AdminLevel::Admin,
        ("POST", ["tokens"] | ["tokens", _, "freeze" | "unfreeze" | "revoke" | "renew"]) => {
            AdminLevel::Admin
        }
        ("PATCH", ["settings"]) => AdminLevel::Admin,
        // Main Agent: its history and memory carry fleet content, so reads are operator too.
        (
            "GET",
            [
                "main",
                "prompt" | "history" | "memory" | "handoffs" | "designs" | "stream",
            ]
            | ["provision"]
            | ["projects"]
            | ["projects", _],
        ) => AdminLevel::Operator,
        ("POST", ["main", "prompt" | "cancel" | "approve"] | ["main", "ask", _]) => {
            AdminLevel::Operator
        }
        // Skills steer agents: reading and writing them is admin.
        ("GET", ["main", "skills"] | ["projects", _, "skills"])
        | ("PUT" | "DELETE", ["main", "skills", _] | ["projects", _, "skills", _]) => {
            AdminLevel::Admin
        }
        // Provision decisions/claims and project mutations are admin.
        ("POST", ["provision", _, "approve" | "deny" | "claim"]) => AdminLevel::Admin,
        ("POST", ["projects"]) | ("PUT" | "DELETE", ["projects", _]) => AdminLevel::Admin,
        // Network and container policy of a project: admin.
        ("PUT", ["projects", _, "escape", "net_policy" | "podman_policy"]) => AdminLevel::Admin,
        // Account quotas/strategy, role candidates, Main Agent mode/config and schedules are fleet-wide: admin only.
        ("GET", ["accounts"] | ["roles"] | ["main", "config" | "schedules"])
        | ("PUT", ["main", "mode"] | ["roles"])
        | ("PATCH", ["main", "config"] | ["accounts", "strategy"])
        | ("DELETE", ["main", "schedules", _]) => AdminLevel::Admin,
        _ => AdminLevel::Admin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AdminLevel::*;

    fn binding(subject: &str, role: AdminLevel, tags: &[&str]) -> GroupBinding {
        GroupBinding {
            id: subject.into(),
            subject: subject.into(),
            role,
            scope_tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    fn tags(t: &[&str]) -> Vec<String> {
        t.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn scoped_rbac_and_anti_escalation() {
        let b = vec![
            binding("group:support", Operator, &["dept:finance", "loc:ist"]),
            binding("user:boss", Admin, &["loc:ist"]),
            binding("user:empty", Admin, &[]),
        ];
        let both = tags(&["dept:finance", "loc:ist"]);
        assert!(authorize_worker_scope(&b, "group:support", &both));
        assert!(!authorize_worker_scope(
            &b,
            "group:support",
            &tags(&["loc:ist"])
        ));
        assert!(!authorize_worker_scope(&b, "group:other", &both));
        assert!(!authorize_worker_scope(&b, "user:empty", &both));

        let boss = tags(&["user:boss"]);
        assert!(may_retag(&b, &boss, &both, &tags(&["loc:ist"])));
        // Cannot move a worker out of scope, nor pull one in.
        assert!(!may_retag(&b, &boss, &both, &tags(&["loc:ank"])));
        assert!(!may_retag(&b, &boss, &tags(&["loc:ank"]), &both));
        // Operator scope is not enough to retag.
        assert!(!may_retag(&b, &tags(&["group:support"]), &both, &both));
    }

    #[test]
    fn scoped_routes_default_to_deny() {
        assert_eq!(scope_rule("GET", "/api/workers"), ScopeRule::Filtered);
        assert_eq!(
            scope_rule("PATCH", "/api/workers/w1"),
            ScopeRule::Worker("w1")
        );
        assert_eq!(
            scope_rule("POST", "/api/exec/b-1/cancel"),
            ScopeRule::Bulk("b-1")
        );
        for (m, p) in [
            ("GET", "/api/tokens"),
            ("GET", "/api/audit"),
            ("GET", "/api/events"),
            ("GET", "/api/exec"),
            ("GET", "/api/workers/install-command"),
            ("POST", "/api/agent/prompt"),
            ("POST", "/api/groups"),
            ("POST", "/api/jobs"),
            ("POST", "/api/enroll"),
            ("POST", "/api/tasks/t/rerun"),
            ("DELETE", "/api/totp/cli:admin"),
            ("DELETE", "/api/totp/cli%3Aadmin"),
            ("GET", "/api/brand-new"),
        ] {
            assert_eq!(scope_rule(m, p), ScopeRule::Deny, "{m} {p}");
        }
    }

    #[test]
    fn permission_table() {
        let cases = [
            ("GET", "/api/overview", Viewer),
            ("GET", "/api/connections", Viewer),
            ("GET", "/api/tokens", Viewer),
            ("GET", "/api/tokens/presets", Viewer),
            ("GET", "/api/settings", Viewer),
            ("PATCH", "/api/settings", Admin),
            ("POST", "/api/settings", Admin),
            ("POST", "/api/tokens/tk_ab/renew", Admin),
            ("GET", "/api/audit", Viewer),
            ("GET", "/api/agent/config", Viewer),
            ("GET", "/api/events", Viewer),
            ("GET", "/api/agent/stream", Viewer),
            ("GET", "/", Viewer),
            ("GET", "/api/session", Viewer),
            ("GET", "/api/unknown/future", Admin),
            ("GET", "/overview", Admin),
            ("GET", "/api/tokens/extra", Admin),
            ("GET", "/api/agent/secret", Admin),
            ("POST", "/api/logout", Viewer),
            ("POST", "/api/reauth", Viewer),
            ("GET", "/api/totp/status", Viewer),
            ("POST", "/api/totp/enroll", Viewer),
            ("POST", "/api/totp/confirm", Viewer),
            ("POST", "/api/totp/disable", Viewer),
            ("DELETE", "/api/totp/cli%3Aadmin", Admin),
            ("POST", "/api/totp/other", Admin),
            ("POST", "/api/agent/prompt", Operator),
            ("POST", "/api/agent/cancel", Operator),
            ("POST", "/api/agent/reset", Operator),
            ("POST", "/api/agent/approve", Operator),
            ("POST", "/api/connections/7/disconnect", Operator),
            ("GET", "/api/workers", Viewer),
            ("GET", "/api/workers/w1/stream", Operator),
            ("GET", "/api/workers/w1/logs", Operator),
            ("GET", "/api/workers/w1/processes", Operator),
            ("POST", "/api/workers/w1/processes/kill", Operator),
            ("GET", "/api/workers/w1/sessions", Operator),
            ("GET", "/api/workers/w1/sessions/abc", Operator),
            ("POST", "/api/workers/w1/sessions/abc/resume", Operator),
            ("POST", "/api/workers/w1/sessions/abc/terminate", Operator),
            ("GET", "/api/workers/w1/files", Operator),
            ("GET", "/api/workers/w1/files/download", Operator),
            ("POST", "/api/workers/w1/files/upload", Admin),
            ("POST", "/api/files/copy", Admin),
            ("POST", "/api/workers/w1/files", Admin),
            ("DELETE", "/api/workers/w1/files", Admin),
            ("GET", "/api/workers/w1/files/upload", Admin),
            ("GET", "/api/workers/w1/files/other", Admin),
            ("POST", "/api/workers/w1/sessions", Admin),
            ("DELETE", "/api/workers/w1/sessions/abc", Admin),
            ("GET", "/api/workers/w1/sessions/abc/resume", Admin),
            ("POST", "/api/workers/w1/sessions/abc/other", Admin),
            ("POST", "/api/workers/w1/logs", Admin),
            ("POST", "/api/workers/w1/processes", Admin),
            ("GET", "/api/workers/w1/processes/kill", Admin),
            ("PATCH", "/api/workers/w1", Operator),
            ("POST", "/api/workers/w1/control", Operator),
            ("POST", "/api/workers/w1/prompt", Operator),
            ("POST", "/api/workers/w1/exec", Operator),
            ("POST", "/api/workers/w1/cancel", Operator),
            ("POST", "/api/exec", Operator),
            ("GET", "/api/exec", Operator),
            ("GET", "/api/exec/b-1", Operator),
            ("GET", "/api/exec/b-1/stream", Operator),
            ("POST", "/api/exec/b-1/cancel", Operator),
            ("GET", "/api/exec/b-1/unknown", Admin),
            ("POST", "/api/exec/b-1/other", Admin),
            ("DELETE", "/api/exec/b-1", Admin),
            ("GET", "/api/tasks", Viewer),
            ("GET", "/api/tasks/t-1", Viewer),
            ("GET", "/api/tasks/t-1/output", Operator),
            ("POST", "/api/tasks/t-1/rerun", Operator),
            ("GET", "/api/tasks/t-1/unknown", Admin),
            ("GET", "/api/tasks/t-1/output/extra", Admin),
            ("POST", "/api/tasks", Admin),
            ("POST", "/api/tasks/t-1/other", Admin),
            ("DELETE", "/api/tasks/t-1", Admin),
            ("DELETE", "/api/workers/w1", Admin),
            ("POST", "/api/enroll", Admin),
            ("POST", "/api/workers/w1/approve", Admin),
            ("POST", "/api/workers/w1/reject", Admin),
            ("POST", "/api/workers/w1/freeze", Admin),
            ("POST", "/api/workers/w1/unfreeze", Admin),
            ("POST", "/api/workers/w1/revoke", Admin),
            ("POST", "/api/workers/w1/reactivate", Admin),
            ("GET", "/api/workers/w1/freeze", Admin),
            ("POST", "/api/workers/w1/shell/ticket", Admin),
            ("GET", "/api/workers/w1/shell", Admin),
            ("GET", "/api/workers/w1/shells", Admin),
            ("POST", "/api/workers/w1/shells", Admin),
            ("GET", "/api/recordings", Admin),
            ("GET", "/api/recordings/s-1-1700000000000", Admin),
            ("POST", "/api/recordings", Admin),
            ("DELETE", "/api/recordings/s-1-1700000000000", Admin),
            ("PUT", "/api/workers/w1", Admin),
            ("GET", "/api/workers/w1", Admin),
            ("POST", "/api/workers", Admin),
            ("POST", "/api/workers/w1/other", Admin),
            ("POST", "/api/tokens", Admin),
            ("POST", "/api/tokens/tk_ab/freeze", Admin),
            ("POST", "/api/tokens/tk_ab/unfreeze", Admin),
            ("POST", "/api/tokens/tk_ab/revoke", Admin),
            ("GET", "/api/runbooks", Viewer),
            ("GET", "/api/runbooks/rb_1", Viewer),
            ("POST", "/api/runbooks", Admin),
            ("PUT", "/api/runbooks/rb_1", Admin),
            ("DELETE", "/api/runbooks/rb_1", Admin),
            ("POST", "/api/runbooks/rb_1/run", Operator),
            ("GET", "/api/runbooks/rb_1/extra", Admin),
            ("POST", "/api/runbooks/rb_1/other", Admin),
            ("POST", "/api/runbooks/rb_1/run/extra", Admin),
            ("DELETE", "/api/runbooks", Admin),
            ("PUT", "/api/runbooks", Admin),
            ("GET", "/api/approvals", Operator),
            ("POST", "/api/approvals/ap-1", Operator),
            ("GET", "/api/approvals/ap-1", Admin),
            ("POST", "/api/approvals", Admin),
            ("DELETE", "/api/approvals/ap-1", Admin),
            ("POST", "/api/approvals/ap-1/x", Admin),
            ("GET", "/api/tunnels", Operator),
            ("POST", "/api/tunnels", Operator),
            ("DELETE", "/api/tunnels/tn-1", Operator),
            ("POST", "/api/tunnels/vnc", Admin),
            ("POST", "/api/tunnels/rdp", Admin),
            ("PUT", "/api/tunnels/tn-1", Admin),
            ("GET", "/api/inventory", Viewer),
            ("GET", "/api/usage", Viewer),
            ("GET", "/api/device-owners", Viewer),
            ("POST", "/api/device-owners", Admin),
            ("GET", "/api/jobs", Operator),
            ("POST", "/api/jobs", Operator),
            ("DELETE", "/api/jobs/job_1", Operator),
            ("POST", "/api/workers/w1/inventory", Operator),
            ("GET", "/api/groups", Admin),
            ("POST", "/api/groups", Admin),
            ("DELETE", "/api/groups/g1", Admin),
            ("GET", "/api/webhooks", Admin),
            ("POST", "/api/webhooks", Admin),
            ("DELETE", "/api/webhooks/wh_1", Admin),
            ("GET", "/api/telegram", Admin),
            ("PUT", "/api/telegram", Admin),
            ("POST", "/api/telegram/test", Admin),
            ("GET", "/api/telegram/commands", Admin),
            ("PUT", "/api/telegram/commands", Admin),
            ("GET", "/api/main/skills", Admin),
            ("PUT", "/api/main/skills/a", Admin),
            ("DELETE", "/api/main/skills/a", Admin),
            ("GET", "/api/projects/p/skills", Admin),
            ("PUT", "/api/projects/p/skills/a", Admin),
            ("DELETE", "/api/projects/p/skills/a", Admin),
            // Device pairing & enroll listing are strictly Admin-only.
            ("GET", "/api/enroll", Admin),
            ("POST", "/api/enroll", Admin),
            ("GET", "/api/pairings", Admin),
            ("POST", "/api/pairings/approve", Admin),
            ("POST", "/api/pairings/pr_deadbeef/approve", Admin),
            ("POST", "/api/pairings/pr_deadbeef/deny", Admin),
            // Account quotas, Main Agent mode/config and schedules are Admin-only.
            ("GET", "/api/accounts", Admin),
            ("POST", "/api/accounts", Admin),
            ("PATCH", "/api/accounts/strategy", Admin),
            ("GET", "/api/main/config", Admin),
            ("PATCH", "/api/main/config", Admin),
            ("PUT", "/api/main/mode", Admin),
            ("GET", "/api/main/schedules", Admin),
            ("DELETE", "/api/main/schedules/sch-1", Admin),
            ("POST", "/api/main/schedules", Admin),
            ("GET", "/api/main/prompt", Operator),
            // Unknown mutating routes fail closed to admin.
            ("POST", "/api/shell", Admin),
            ("DELETE", "/api/tokens/tk_ab", Admin),
            ("PUT", "/api/agent/prompt", Admin),
        ];
        for (m, p, want) in cases {
            assert_eq!(required_level(m, p), want, "{m} {p}");
        }
        assert!(Viewer < Operator && Operator < Admin);
    }

    #[test]
    fn accounts_and_main_config_routes_are_admin_and_deny_scoped_sessions() {
        for (m, p) in [
            ("GET", "/api/accounts"),
            ("PATCH", "/api/accounts/strategy"),
            ("GET", "/api/main/config"),
            ("PATCH", "/api/main/config"),
            ("PUT", "/api/main/mode"),
            ("GET", "/api/main/schedules"),
            ("DELETE", "/api/main/schedules/sch-1"),
        ] {
            assert_eq!(scope_rule(m, p), ScopeRule::Deny, "{m} {p}");
        }
    }

    #[test]
    fn project_policy_routes_are_admin_and_deny_scoped_sessions() {
        for p in [
            "/api/projects/p/escape/net_policy",
            "/api/projects/p/escape/podman_policy",
        ] {
            assert_eq!(scope_rule("PUT", p), ScopeRule::Deny, "{p}");
            assert_eq!(required_level("PUT", p), Admin, "{p}");
        }
    }

    #[test]
    fn pairing_and_enroll_routes_deny_scoped_sessions() {
        for (m, p) in [
            ("GET", "/api/enroll"),
            ("POST", "/api/enroll"),
            ("GET", "/api/pairings"),
            ("POST", "/api/pairings/approve"),
            ("POST", "/api/pairings/pr_12345678/approve"),
            ("POST", "/api/pairings/pr_12345678/deny"),
        ] {
            assert_eq!(scope_rule(m, p), ScopeRule::Deny, "{m} {p}");
            assert_eq!(required_level(m, p), Admin, "{m} {p}");
        }
    }
}
