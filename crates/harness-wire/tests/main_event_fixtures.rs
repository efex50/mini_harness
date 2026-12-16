//! Frozen-sample parity tests for the typed Main Agent events.
//!
//! Every sample below is a `json!` literal written by hand exactly as the server producers emit it
//! (`admin/agent/*`, `main_agent/{mod,workflow}.rs`, `fleet/events.rs`). The typed model must
//! round-trip each of them without changing a single value.

use harness_wire::main_events::{
    HandoffProgressPayload, KINDS, MainEventBody, MainEventFrame, TurnDonePayload,
};
use serde_json::{Value, json};

/// `(label, kind, payload)`; the label names the shape variant for failure messages.
fn samples() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        // ---- forwarded AdminAgent kinds (inner "kind") ----
        (
            "user",
            "user",
            json!({"kind": "user", "text": "deploy the api"}),
        ),
        (
            "agent",
            "agent",
            json!({"kind": "agent", "text": "Working on it."}),
        ),
        (
            "thought",
            "thought",
            json!({"kind": "thought", "text": "check the fleet first"}),
        ),
        (
            "status",
            "status",
            json!({"kind": "status", "text": "Plan:\n1. list workers"}),
        ),
        (
            "error",
            "error",
            json!({"kind": "error", "text": "Could not select model `x`: nope"}),
        ),
        (
            "tool_call",
            "tool_call",
            json!({"kind": "tool_call", "id": "tc_1", "title": "fleet list", "status": "pending"}),
        ),
        (
            "tool_update full",
            "tool_update",
            json!({
                "kind": "tool_update", "id": "tc_1", "title": "fleet list",
                "status": "completed", "output": "w-1 online"
            }),
        ),
        (
            "tool_update nulls",
            "tool_update",
            json!({
                "kind": "tool_update", "id": "tc_2", "title": null, "status": null, "output": null
            }),
        ),
        (
            "config_updated",
            "config_updated",
            json!({
                "kind": "config_updated",
                "status": {"backend": "claude", "model": "sonnet", "busy": false, "models": []}
            }),
        ),
        (
            "blocked with reason",
            "blocked",
            json!({
                "kind": "blocked", "title": "Bash: run ls",
                "reason": "non-admin tool blocked by policy"
            }),
        ),
        (
            "blocked without reason",
            "blocked",
            json!({"kind": "blocked", "title": "fs/read_text_file"}),
        ),
        (
            "approval_request",
            "approval_request",
            json!({
                "kind": "approval_request", "req_id": "apr_3", "tool": "fleet",
                "summary": "fleet exec on all", "args": {"action": "exec", "command": "id"},
                "required_level": "admin"
            }),
        ),
        (
            "approval_resolved",
            "approval_resolved",
            json!({
                "kind": "approval_resolved", "req_id": "apr_3", "allowed": true,
                "by": "admin-alice", "source": "telegram"
            }),
        ),
        (
            "tool ok",
            "tool",
            json!({"kind": "tool", "name": "fleet", "summary": "fleet list", "is_error": false}),
        ),
        (
            "tool error",
            "tool",
            json!({"kind": "tool", "name": "nope", "summary": "unknown admin tool: nope", "is_error": true}),
        ),
        (
            "turn_start",
            "turn_start",
            json!({"kind": "turn_start", "backend": "claude"}),
        ),
        ("reset", "reset", json!({"kind": "reset"})),
        (
            "turn_done ok",
            "turn_done",
            json!({"kind": "turn_done", "ok": true, "stop_reason": "end_turn"}),
        ),
        (
            "turn_done error",
            "turn_done",
            json!({"kind": "turn_done", "ok": false, "error": "turn terminated unexpectedly"}),
        ),
        // ---- hub-native kinds (no inner tag) ----
        (
            "mode_changed",
            "mode_changed",
            json!({"approval_mode": "auto-safe"}),
        ),
        (
            "compacted size",
            "compacted",
            json!({"turns": 42, "chars": 120000, "reason": "size", "idle_secs": null}),
        ),
        (
            "compacted idle",
            "compacted",
            json!({"turns": 5, "chars": 900, "reason": "idle", "idle_secs": 3600}),
        ),
        (
            "queue_updated empty",
            "queue_updated",
            json!({"queued": 0, "items": []}),
        ),
        (
            "queue_updated items",
            "queue_updated",
            json!({
                "queued": 2,
                "items": [
                    {"id": 1, "source": "web", "kind": "queued", "text": "first"},
                    {"id": 2, "source": "telegram", "kind": "steer", "text": "second"}
                ]
            }),
        ),
        (
            "ask_human tool",
            "ask_human",
            json!({"ask": {
                "ask_id": "ask_1", "question": "Proceed?",
                "options": ["yes", "no"], "expires_at": 1_700_000_300u64
            }}),
        ),
        (
            "ask_human handoff",
            "ask_human",
            json!({"handoff_id": "h_7", "ask": {
                "ask_id": "ask_2", "question": "Adopt the plan?",
                "options": ["adopt", "revise", "drop"], "expires_at": 1_700_000_600u64
            }}),
        ),
        ("ask_resolved", "ask_resolved", json!({"ask_id": "ask_1"})),
        (
            "handoff_note",
            "handoff_note",
            json!({"id": "h_7", "text": "Phase 1 finished."}),
        ),
        (
            "handoff_progress phase",
            "handoff_progress",
            json!({"id": "h_7", "phase": "draft", "summary": "Draft 1 written"}),
        ),
        (
            "handoff_progress step",
            "handoff_progress",
            json!({"id": "h_7", "event": "tool_call", "title": "read src/lib.rs"}),
        ),
        (
            "handoff_progress step nulls",
            "handoff_progress",
            json!({"id": "h_7", "event": null, "title": null}),
        ),
        (
            "handoff_done",
            "handoff_done",
            json!({
                "id": "h_7", "state": "done",
                "outcome": {"completed": {"summary": "all green"}}
            }),
        ),
        (
            "handoff_error",
            "handoff_error",
            json!({"id": "h_7", "error": "plan hash mismatch"}),
        ),
        // ---- fleet-forwarded kinds (inner "type") ----
        (
            "provision_card",
            "provision_card",
            json!({
                "type": "provision_requested", "id": "pr_1", "name": "gpu-box",
                "request": {"kind": "worker", "profile": "restricted", "tags": ["gpu", "eu"]},
                "origin": "main", "note": "need a gpu worker", "params_hash": "ab12cd34",
                "expires_at": 1_700_003_600u64
            }),
        ),
        (
            "provision_resolved",
            "provision_resolved",
            json!({
                "type": "provision_resolved", "id": "pr_1", "approved": true,
                "by": "admin-alice", "source": "telegram"
            }),
        ),
        (
            "worker_approval no task",
            "worker_approval",
            json!({
                "type": "worker_approval_requested", "approval_id": "ap-1", "worker_id": "w-1",
                "task_id": null, "owner": "alice", "title": "rm -rf build",
                "created_ms": 1_700_000_000_000u64
            }),
        ),
        (
            "worker_approval with task",
            "worker_approval",
            json!({
                "type": "worker_approval_requested", "approval_id": "ap-2", "worker_id": "w-2",
                "task_id": "t-9", "owner": "bob", "title": "cargo build",
                "created_ms": 1_700_000_001_000u64
            }),
        ),
        (
            "worker_approval_resolved",
            "worker_approval_resolved",
            json!({
                "type": "worker_approval_resolved", "approval_id": "ap-1", "worker_id": "w-1",
                "allowed": false, "by": "system", "source": "timeout"
            }),
        ),
    ]
}

#[test]
fn every_sample_round_trips_through_the_typed_body() {
    for (label, kind, payload) in samples() {
        let body = MainEventBody::from_parts(kind, payload.clone());
        assert!(
            !matches!(body, MainEventBody::Unknown { .. }),
            "{label}: decoded as Unknown"
        );
        assert_eq!(body.kind(), kind, "{label}: kind");
        assert_eq!(body.to_payload(), payload, "{label}: payload");
        // Compact text parity as well (key order is value-independent without preserve_order).
        let text = serde_json::to_string(&body.to_payload()).unwrap();
        let reparsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reparsed, payload, "{label}: text round trip");
    }
}

#[test]
fn kinds_and_samples_cover_each_other() {
    let samples = samples();
    for kind in KINDS {
        assert!(
            samples.iter().any(|(_, k, _)| k == kind),
            "KINDS entry `{kind}` has no sample"
        );
    }
    for (label, kind, _) in &samples {
        assert!(KINDS.contains(kind), "{label}: kind `{kind}` not in KINDS");
    }
    let mut sorted = KINDS.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), KINDS.len(), "KINDS has duplicates");
}

#[test]
fn frame_round_trips_for_every_sample() {
    for (label, kind, payload) in samples() {
        let body = MainEventBody::from_parts(kind, payload.clone());
        let frame = MainEventFrame::new(7, 1000, &body);
        let wire = serde_json::to_value(&frame).unwrap();
        assert_eq!(
            wire,
            json!({"id": 7, "ts_ms": 1000, "kind": kind, "payload": payload}),
            "{label}: frame JSON"
        );
        let back: MainEventFrame = serde_json::from_value(wire).unwrap();
        assert_eq!(back, frame, "{label}: frame decode");
        assert_eq!(back.body(), body, "{label}: frame body");
    }
}

#[test]
fn frame_missing_numbers_default_to_zero() {
    let frame: MainEventFrame =
        serde_json::from_value(json!({"kind": "agent", "payload": {"kind": "agent", "text": "x"}}))
            .unwrap();
    assert_eq!((frame.id, frame.ts_ms), (0, 0));
    assert_eq!(frame.kind, "agent");
    assert!(matches!(frame.body(), MainEventBody::Agent(p) if p.text == "x"));

    let empty: MainEventFrame = serde_json::from_value(json!({})).unwrap();
    assert_eq!((empty.id, empty.ts_ms, empty.kind.as_str()), (0, 0, ""));
    assert_eq!(empty.payload, Value::Null);
    assert!(matches!(empty.body(), MainEventBody::Unknown { .. }));
}

#[test]
fn unknown_kind_keeps_the_payload_untouched() {
    let payload = json!({"kind": "from_the_future", "n": 1, "nested": {"a": [1, 2]}});
    let body = MainEventBody::from_parts("from_the_future", payload.clone());
    assert_eq!(
        body,
        MainEventBody::Unknown {
            kind: "from_the_future".into(),
            payload: payload.clone()
        }
    );
    assert_eq!(body.kind(), "from_the_future");
    assert_eq!(body.to_payload(), payload);

    // Even a non-object payload of an unknown kind survives as is.
    let odd = MainEventBody::from_parts("from_the_future", json!([1, 2, 3]));
    assert_eq!(odd.to_payload(), json!([1, 2, 3]));
}

#[test]
fn known_kind_with_extra_fields_decodes_and_drops_them_on_reencode() {
    // Documented behaviour: unknown fields are ignored on decode, so a *known* kind does not
    // re-encode them. Only `Unknown` is lossless.
    let sent = json!({"kind": "agent", "text": "hi", "future_field": {"x": 1}});
    let body = MainEventBody::from_parts("agent", sent);
    assert!(matches!(&body, MainEventBody::Agent(p) if p.text == "hi"));
    assert_eq!(body.to_payload(), json!({"kind": "agent", "text": "hi"}));

    let sent = json!({"approval_mode": "ask", "extra": true});
    let body = MainEventBody::from_parts("mode_changed", sent);
    assert!(matches!(&body, MainEventBody::ModeChanged(p) if p.approval_mode == "ask"));
    assert_eq!(body.to_payload(), json!({"approval_mode": "ask"}));
}

#[test]
fn non_object_payloads_of_known_kinds_become_unknown() {
    for kind in KINDS {
        for payload in [
            json!("x"),
            json!(5),
            json!([1, "a"]),
            json!(["x"]),
            Value::Null,
        ] {
            let body = MainEventBody::from_parts(kind, payload.clone());
            assert_eq!(
                body,
                MainEventBody::Unknown {
                    kind: (*kind).into(),
                    payload: payload.clone()
                },
                "{kind} with {payload}"
            );
            assert_eq!(body.to_payload(), payload);
        }
    }
}

#[test]
fn wrong_typed_numbers_make_the_event_unknown() {
    // Numeric fields are not lenient: the raw payload is preserved instead.
    let payload = json!({"turns": "many", "chars": 1, "reason": "size", "idle_secs": null});
    let body = MainEventBody::from_parts("compacted", payload.clone());
    assert_eq!(
        body,
        MainEventBody::Unknown {
            kind: "compacted".into(),
            payload
        }
    );
}

#[test]
fn inner_tag_is_ignored_on_decode_and_readded_on_encode() {
    // Forwarded kind without the inner `kind`.
    let body = MainEventBody::from_parts("agent", json!({"text": "x"}));
    assert!(matches!(&body, MainEventBody::Agent(p) if p.text == "x"));
    assert_eq!(body.to_payload(), json!({"kind": "agent", "text": "x"}));

    // Reset without the inner tag.
    let body = MainEventBody::from_parts("reset", json!({}));
    assert!(matches!(body, MainEventBody::Reset(_)));
    assert_eq!(body.to_payload(), json!({"kind": "reset"}));

    // A mismatching inner tag is replaced by the frame kind.
    let body = MainEventBody::from_parts("agent", json!({"kind": "thought", "text": "x"}));
    assert!(matches!(body, MainEventBody::Agent(_)));
    assert_eq!(body.to_payload(), json!({"kind": "agent", "text": "x"}));

    // Fleet kind without `type` gets the FleetEvent tag.
    let body = MainEventBody::from_parts(
        "worker_approval_resolved",
        json!({"approval_id": "ap-1", "worker_id": "w-1", "allowed": true, "by": "a", "source": "web"}),
    );
    let payload = body.to_payload();
    assert_eq!(payload["type"], "worker_approval_resolved");
    assert_eq!(payload["allowed"], true);

    // Hub-native kinds never gain a tag.
    let body = MainEventBody::from_parts("ask_resolved", json!({"ask_id": "a1", "kind": "zzz"}));
    assert_eq!(body.to_payload(), json!({"ask_id": "a1"}));
}

#[test]
fn missing_fields_default() {
    let body = MainEventBody::from_parts("agent", json!({"kind": "agent"}));
    assert!(matches!(&body, MainEventBody::Agent(p) if p.text.is_empty()));
    assert_eq!(body.to_payload(), json!({"kind": "agent", "text": ""}));

    let body = MainEventBody::from_parts("tool_update", json!({"kind": "tool_update"}));
    assert_eq!(
        body.to_payload(),
        json!({"kind": "tool_update", "id": "", "title": null, "status": null, "output": null})
    );

    let body = MainEventBody::from_parts(
        "worker_approval",
        json!({"type": "worker_approval_requested"}),
    );
    assert!(matches!(&body, MainEventBody::WorkerApproval(p) if p.task_id.is_none()));
}

#[test]
fn wrong_typed_text_and_bool_fields_stay_known() {
    let body = MainEventBody::from_parts("agent", json!({"kind": "agent", "text": 5}));
    assert!(matches!(&body, MainEventBody::Agent(p) if p.text == "5"));

    let body = MainEventBody::from_parts("agent", json!({"text": true}));
    assert!(matches!(&body, MainEventBody::Agent(p) if p.text == "true"));

    let body = MainEventBody::from_parts("agent", json!({"text": {"a": 1}}));
    assert!(matches!(&body, MainEventBody::Agent(p) if p.text == "{\"a\":1}"));

    let body = MainEventBody::from_parts("agent", json!({"text": null}));
    assert!(matches!(&body, MainEventBody::Agent(p) if p.text.is_empty()));

    // Optional text: null -> None, other -> compact JSON text.
    let body = MainEventBody::from_parts(
        "tool_update",
        json!({"id": "t", "title": 7, "output": null}),
    );
    match &body {
        MainEventBody::ToolUpdate(p) => {
            assert_eq!(p.title.as_deref(), Some("7"));
            assert_eq!(p.output, None);
            assert_eq!(p.status, None);
        }
        other => panic!("expected ToolUpdate, got {other:?}"),
    }

    // Bools: non-bool -> false.
    let body = MainEventBody::from_parts(
        "approval_resolved",
        json!({"kind": "approval_resolved", "allowed": "yes"}),
    );
    assert!(matches!(&body, MainEventBody::ApprovalResolved(p) if !p.allowed));

    let body = MainEventBody::from_parts("tool", json!({"name": "x", "is_error": 1}));
    assert!(matches!(&body, MainEventBody::Tool(p) if !p.is_error));

    // Non-array options -> empty list.
    let body = MainEventBody::from_parts(
        "ask_human",
        json!({"ask": {"ask_id": "a", "options": "yes"}}),
    );
    assert!(matches!(&body, MainEventBody::AskHuman(p) if p.ask.options.is_empty()));
}

#[test]
fn turn_done_ok_is_lenient() {
    let body = MainEventBody::from_parts("turn_done", json!({"kind": "turn_done", "ok": "yes"}));
    let MainEventBody::TurnDone(p) = &body else {
        panic!("expected TurnDone, got {body:?}");
    };
    assert_eq!(p.ok, None);
    assert!(p.ok_or_default());
    // `ok` absent -> not serialized.
    assert_eq!(body.to_payload(), json!({"kind": "turn_done"}));

    let failed = TurnDonePayload {
        ok: None,
        stop_reason: None,
        error: Some("boom".into()),
    };
    assert!(!failed.ok_or_default());
    let explicit = TurnDonePayload {
        ok: Some(false),
        ..Default::default()
    };
    assert!(!explicit.ok_or_default());
    assert!(TurnDonePayload::default().ok_or_default());
}

#[test]
fn handoff_progress_shapes_pick_the_right_variant() {
    let phase = MainEventBody::from_parts(
        "handoff_progress",
        json!({"id": "h_1", "phase": "draft", "summary": "s"}),
    );
    match &phase {
        MainEventBody::HandoffProgress(HandoffProgressPayload::Phase(p)) => {
            assert_eq!(
                (p.id.as_str(), p.phase.as_str(), p.summary.as_str()),
                ("h_1", "draft", "s")
            );
        }
        other => panic!("expected Phase, got {other:?}"),
    }

    let step = MainEventBody::from_parts(
        "handoff_progress",
        json!({"id": "h_1", "event": "tool_call", "title": "read"}),
    );
    match &step {
        MainEventBody::HandoffProgress(HandoffProgressPayload::Step(p)) => {
            assert_eq!(p.id, "h_1");
            assert_eq!(p.event, Some(json!("tool_call")));
            assert_eq!(p.title, Some(json!("read")));
        }
        other => panic!("expected Step, got {other:?}"),
    }

    let nulls = MainEventBody::from_parts(
        "handoff_progress",
        json!({"id": "h_1", "event": null, "title": null}),
    );
    assert!(matches!(
        &nulls,
        MainEventBody::HandoffProgress(HandoffProgressPayload::Step(p))
            if p.event.is_none() && p.title.is_none()
    ));
    assert_eq!(
        nulls.to_payload(),
        json!({"id": "h_1", "event": null, "title": null})
    );
}

#[test]
fn ask_human_handoff_id_is_optional_on_the_wire() {
    let tool = MainEventBody::from_parts(
        "ask_human",
        json!({"ask": {"ask_id": "a", "question": "q", "options": ["x"], "expires_at": 9}}),
    );
    let MainEventBody::AskHuman(p) = &tool else {
        panic!("expected AskHuman");
    };
    assert_eq!(p.handoff_id, None);
    assert!(tool.to_payload().get("handoff_id").is_none());

    let wf = MainEventBody::from_parts(
        "ask_human",
        json!({"handoff_id": "h_1", "ask": {"ask_id": "a", "question": "q", "options": [], "expires_at": 9}}),
    );
    assert!(matches!(&wf, MainEventBody::AskHuman(p) if p.handoff_id.as_deref() == Some("h_1")));
}

#[test]
fn provision_card_helpers_read_the_request() {
    let (_, _, payload) = samples()
        .into_iter()
        .find(|(label, _, _)| *label == "provision_card")
        .unwrap();
    let MainEventBody::ProvisionCard(card) = MainEventBody::from_parts("provision_card", payload)
    else {
        panic!("expected ProvisionCard");
    };
    assert_eq!(card.profile(), Some("restricted"));
    assert_eq!(card.tags(), vec!["gpu".to_string(), "eu".to_string()]);
    assert_eq!((card.id.as_str(), card.name.as_str()), ("pr_1", "gpu-box"));
    assert_eq!(card.expires_at, 1_700_003_600);

    // Requests without profile/tags (e.g. reactivate) and non-string entries.
    let body = MainEventBody::from_parts(
        "provision_card",
        json!({
            "type": "provision_requested", "id": "pr_2", "name": "n",
            "request": {"kind": "reactivate", "worker_id": "w-1"},
            "origin": "main", "note": "", "params_hash": "h", "expires_at": 1
        }),
    );
    let MainEventBody::ProvisionCard(card) = body else {
        panic!("expected ProvisionCard");
    };
    assert_eq!(card.profile(), None);
    assert!(card.tags().is_empty());

    let body = MainEventBody::from_parts(
        "provision_card",
        json!({"request": {"profile": 5, "tags": ["a", 1, null, "b"]}}),
    );
    let MainEventBody::ProvisionCard(card) = body else {
        panic!("expected ProvisionCard");
    };
    assert_eq!(card.profile(), None);
    assert_eq!(card.tags(), vec!["a".to_string(), "b".to_string()]);
}
