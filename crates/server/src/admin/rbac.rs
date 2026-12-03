//! Central permission table for the admin HTTP API: `(method, path)` -> minimum [`AdminLevel`].

use crate::fleet::tokens::AdminLevel;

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
                | "tasks" | "runbooks" | "stats" | "settings",
            ]
            | ["tokens", "presets"]
            | ["tasks", _]
            | ["runbooks", _]
            | ["agent", "config" | "stream"],
        ) if path.starts_with("/api/") => AdminLevel::Viewer,
        ("POST", ["logout"] | ["reauth"]) => AdminLevel::Viewer,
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
        // R1: raw tunnels are operator (desktop ports are raised to admin in the handler); the
        // browser VNC/RDP tickets fall through to admin.
        ("GET", ["tunnels"]) | ("POST", ["tunnels"]) | ("DELETE", ["tunnels", _]) => {
            AdminLevel::Operator
        }
        ("DELETE", ["workers", _]) => AdminLevel::Admin,
        ("POST", ["workers", _, "leases"]) | ("DELETE", ["workers", _, "leases", _]) => {
            AdminLevel::Admin
        }
        ("POST", ["enroll"]) => AdminLevel::Admin,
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
        _ => AdminLevel::Admin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AdminLevel::*;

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
}
