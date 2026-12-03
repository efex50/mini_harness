//! Actionable hints appended to fleet worker/controller errors (U7).

/// Returns the next-step hint that matches an error/status message, if any.
///
/// Matching is deliberately keyword based so it works for worker-side text, server welcome
/// messages, and controller-side RPC errors without changing any machine-readable error codes.
pub fn hint_for(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("identity mismatch")
        || lower.contains("identity uses")
        || lower.contains("bound to an ed25519 identity")
        || lower.contains("worker id is bound")
        || lower.contains("ed25519 public key")
    {
        return Some(
            "use the worker's --identity-file (worker-identity.json), or reactivate the worker in the admin panel (Workers -> Reactivate)",
        );
    }
    if lower.contains("activation token")
        && (lower.contains("expired")
            || lower.contains("exhausted")
            || lower.contains("max uses")
            || lower.contains("frozen")
            || lower.contains("invalid"))
    {
        return Some(
            "generate a new activation token in the admin panel (Workers -> Add worker / Enroll) and retry",
        );
    }
    if lower.contains("non-interactive")
        || (lower.contains("denied") && lower.contains("ask"))
        || lower.contains("requires approval")
        || lower.contains("permission denied")
    {
        return Some(
            "approve the request in the admin panel (Approvals), or start the worker with --permission auto-all",
        );
    }
    if lower.contains("unauthorized")
        || lower.contains("revoked")
        || lower.contains("token_frozen")
        || lower.contains("token_expired")
    {
        return Some(
            "check the token/worker status in the admin panel (Tokens and Workers) and renew, unfreeze or re-enroll it",
        );
    }
    None
}

/// Appends a next-step hint to `message` when one applies (idempotent).
pub fn with_hint(message: impl AsRef<str>) -> String {
    let message = message.as_ref();
    match hint_for(message) {
        Some(hint) if !message.contains(hint) => format!("{message}; hint: {hint}"),
        _ => message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_errors_point_at_identity_file_or_panel() {
        let out = with_hint("authentication failed: worker id is bound to an Ed25519 identity");
        assert!(out.contains("--identity-file"), "{out}");
        assert!(out.contains("Reactivate"), "{out}");
        assert_eq!(out.matches("hint:").count(), 1);
        // Idempotent.
        assert_eq!(with_hint(&out), out);
    }

    #[test]
    fn ask_mode_exec_errors_point_at_panel_or_auto_all() {
        let out = with_hint("permission denied for shell in non-interactive mode");
        assert!(out.contains("Approvals"), "{out}");
        assert!(out.contains("--permission auto-all"), "{out}");
    }

    #[test]
    fn exhausted_activation_tokens_point_at_new_token() {
        for msg in [
            "activation token has reached max uses",
            "activation token has expired",
            "activation token is frozen",
        ] {
            let out = with_hint(msg);
            assert!(out.contains("generate a new activation token"), "{out}");
            assert!(out.contains("admin panel"), "{out}");
        }
    }

    #[test]
    fn unauthorized_and_revoked_point_at_token_status() {
        for msg in [
            "authentication failed (unauthorized)",
            "worker identity is revoked",
            "token_frozen",
        ] {
            let out = with_hint(msg);
            assert!(out.contains("Tokens and Workers"), "{out}");
        }
        assert_eq!(with_hint("all good"), "all good");
    }
}
