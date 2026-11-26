//! Central permission table for the admin HTTP API: `(method, path)` -> minimum [`AdminLevel`].

use crate::fleet::tokens::AdminLevel;

/// Minimum admin level required for `method` + `path`.
///
/// Known read routes (and the SSE streams) need `viewer`; agent prompt/cancel/reset/approve and
/// connection disconnect need `operator`; everything else (token management and any unknown
/// route, whatever the method) requires `admin` so a new route is never under-protected.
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
            ["session" | "overview" | "connections" | "tokens" | "audit" | "events"]
            | ["agent", "config" | "stream"],
        ) if path.starts_with("/api/") => AdminLevel::Viewer,
        ("POST", ["logout"]) => AdminLevel::Viewer,
        ("POST", ["agent", "prompt" | "cancel" | "reset" | "approve"]) => AdminLevel::Operator,
        ("POST", ["connections", _, "disconnect"]) => AdminLevel::Operator,
        ("POST", ["tokens"] | ["tokens", _, "freeze" | "unfreeze" | "revoke"]) => AdminLevel::Admin,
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
            ("POST", "/api/agent/prompt", Operator),
            ("POST", "/api/agent/cancel", Operator),
            ("POST", "/api/agent/reset", Operator),
            ("POST", "/api/agent/approve", Operator),
            ("POST", "/api/connections/7/disconnect", Operator),
            ("POST", "/api/tokens", Admin),
            ("POST", "/api/tokens/tk_ab/freeze", Admin),
            ("POST", "/api/tokens/tk_ab/unfreeze", Admin),
            ("POST", "/api/tokens/tk_ab/revoke", Admin),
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
