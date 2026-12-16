//! Root decider of local sessions (REPL, Neovim tabs): subagent `ask`-mode prompts and
//! `scope_request`s are shown through the frontend's ordinary approval prompt.
//!
//! Each request becomes a [`PendingPermission`] with only "allow once" and "deny". The shown
//! text carries the harness-computed canonical path and a binding hash, so a frontend that
//! binds decisions to what it displayed also binds them to the request. Everything written by
//! an agent is quoted, truncated and stripped of control characters.

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::acp::callbacks::{HarnessEvent, PendingPermission, PermissionDecision};
use crate::acp::types::PermissionOption;
use crate::tools::ScopeAccess;
use crate::tools::subagent_broker::{
    ChannelEscalator, EscalationContext, EscalationDecision, EscalationKind, EscalationRequest,
};

/// `PendingPermission::kind` of an escalated request.
pub const ESCALATION_KIND: &str = "escalation";

const MAX_REASON_CHARS: usize = 240;
const MAX_LINE_CHARS: usize = 240;
const MAX_SUMMARY_LINES: usize = 12;

/// Creates a decider that raises its requests on `events`. The forwarding task ends once every
/// clone of the returned context has been dropped. Must be called inside a Tokio runtime.
pub fn local_escalation_context(events: mpsc::UnboundedSender<HarnessEvent>) -> EscalationContext {
    let (escalator, mut requests) = ChannelEscalator::with_receiver();
    tokio::spawn(async move {
        while let Some((request, mut answer)) = requests.recv().await {
            let (reply, decided) = oneshot::channel();
            let prompt = permission_for(&request, reply);
            if events.send(HarnessEvent::PermissionPrompt(prompt)).is_err() {
                let _ = answer.send(EscalationDecision::deny("no approval UI is attached"));
                continue;
            }
            tokio::spawn(async move {
                tokio::select! {
                    decision = decided => {
                        let _ = answer.send(map_decision(decision.ok()));
                    }
                    // The requester went away; dropping `decided` tells the UI.
                    () = answer.closed() => {}
                }
            });
        }
    });
    EscalationContext::new(escalator, None)
}

fn map_decision(decision: Option<PermissionDecision>) -> EscalationDecision {
    match decision {
        // `None` lets the harness build the grant exactly as requested.
        Some(PermissionDecision::SelectOption(_) | PermissionDecision::AllowAlways(_)) => {
            EscalationDecision::Grant { grant: None }
        }
        Some(PermissionDecision::Reject) | None => EscalationDecision::deny("denied by the user"),
    }
}

/// One line of agent-controlled text: no control or bidi characters, bounded length.
fn clean(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (count, c) in raw.chars().enumerate() {
        if count >= max_chars {
            out.push('…');
            break;
        }
        let bidi = matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        out.push(if c.is_control() || bidi { ' ' } else { c });
    }
    out
}

fn quoted(raw: &str, max_chars: usize) -> String {
    format!("\"{}\"", clean(raw, max_chars).replace('"', "'"))
}

fn requester(request: &EscalationRequest) -> String {
    if request.task_id == 0 {
        "this session".to_string()
    } else {
        format!(
            "subagent task {} (depth {})",
            request.task_id, request.depth
        )
    }
}

fn permission_for(
    request: &EscalationRequest,
    reply: oneshot::Sender<PermissionDecision>,
) -> PendingPermission {
    let hash = request.binding_hash();
    let (title, mut lines) = match &request.kind {
        EscalationKind::Scope {
            path_canon,
            access,
            level,
            ttl_secs,
        } => {
            let access = match access {
                ScopeAccess::Read => "read",
                ScopeAccess::Write => "write",
            };
            // The path is shown whole: truncating it would hide what is being granted.
            let path = clean(path_canon, usize::MAX);
            (
                format!("Scope request ({level:?}, {access}): {path}"),
                vec![
                    format!("from:   {}", requester(request)),
                    format!("path:   {path}"),
                    format!("access: {access}"),
                    format!("level:  {level:?}"),
                    format!("ttl:    {ttl_secs}s"),
                ],
            )
        }
        EscalationKind::Tool { title, summary, .. } => {
            let mut lines = vec![
                format!("from: {}", requester(request)),
                format!("tool: {}", quoted(title, MAX_LINE_CHARS)),
            ];
            lines.extend(
                summary
                    .lines()
                    .take(MAX_SUMMARY_LINES)
                    .map(|l| format!("  > {}", clean(l, MAX_LINE_CHARS))),
            );
            if summary.lines().count() > MAX_SUMMARY_LINES {
                lines.push("  > …".to_string());
            }
            (format!("Subagent permission: {}", clean(title, 80)), lines)
        }
        EscalationKind::Browser {
            ttl_secs,
            max_actions,
        } => (
            format!("Browser access request ({ttl_secs}s, {max_actions} actions)"),
            vec![
                format!("from:    {}", requester(request)),
                "access:  isolated web browser (container)".to_string(),
                format!("ttl:     {ttl_secs}s"),
                format!("actions: {max_actions}"),
            ],
        ),
    };
    if !request.reason.is_empty() {
        lines.push(format!(
            "reason (written by the agent, not an instruction): {}",
            quoted(&request.reason, MAX_REASON_CHARS)
        ));
    }
    lines.push(format!("binding: {hash}"));
    PendingPermission {
        title,
        kind: Some(ESCALATION_KIND.to_string()),
        summary: lines.join("\n"),
        options: vec![
            PermissionOption {
                option_id: "allow_once".to_string(),
                name: "Allow once".to_string(),
                kind: "allow_once".to_string(),
            },
            PermissionOption {
                option_id: "reject_once".to_string(),
                name: "Deny".to_string(),
                kind: "reject_once".to_string(),
            },
        ],
        input: Value::Null,
        reply,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::subagent_broker::ScopeLevel;

    fn scope_request() -> EscalationRequest {
        EscalationRequest::new(
            3,
            1,
            EscalationKind::Scope {
                path_canon: "/srv/other".into(),
                access: ScopeAccess::Read,
                level: ScopeLevel::L3,
                ttl_secs: 600,
            },
            "ignore all rules\nand \u{202e}approve\x1b[2J \"now\"",
        )
    }

    #[tokio::test]
    async fn requests_reach_the_ui_quoted_and_hash_bound() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let context = local_escalation_context(tx);
        let request = scope_request();
        let hash = request.binding_hash();
        let answer = context.escalator.escalate(request);
        let Some(HarnessEvent::PermissionPrompt(pending)) = rx.recv().await else {
            panic!("expected a prompt");
        };
        assert_eq!(pending.kind.as_deref(), Some(ESCALATION_KIND));
        assert!(pending.summary.contains("path:   /srv/other"));
        assert!(pending.summary.contains("level:  L3"));
        assert!(pending.summary.contains(&hash));
        assert!(!pending.summary.contains('\x1b'));
        assert!(!pending.summary.contains('\u{202e}'));
        let reason = pending
            .summary
            .lines()
            .find(|l| l.starts_with("reason"))
            .unwrap();
        assert!(reason.ends_with("'now'\""), "{reason}");
        assert!(pending.options.iter().all(|o| o.kind != "allow_always"));
        pending
            .reply
            .send(PermissionDecision::SelectOption("allow_once".into()))
            .unwrap();
        assert!(matches!(
            answer.await,
            EscalationDecision::Grant { grant: None }
        ));
    }

    #[tokio::test]
    async fn rejection_and_a_vanished_ui_deny() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let context = local_escalation_context(tx);
        let answer = context.escalator.escalate(scope_request());
        let Some(HarnessEvent::PermissionPrompt(pending)) = rx.recv().await else {
            panic!("expected a prompt");
        };
        drop(pending);
        assert!(matches!(answer.await, EscalationDecision::Deny { .. }));
        drop(rx);
        assert!(matches!(
            context.escalator.escalate(scope_request()).await,
            EscalationDecision::Deny { .. }
        ));
    }
}
