//! S10 freeze tests: pin today's Main Agent event stream (ring, replay, redaction, forwarders,
//! fleet mapping, `admin_events_tx` isolation) before any typed-event refactor. Expected JSON is
//! written literally on purpose; do not derive it from the code under test.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::broadcast;

use harness_wire::main_events::{
    AskHumanPayload, AskResolvedPayload, AskView, CompactedPayload, MainEventBody,
    ModeChangedPayload, QueueUpdatedPayload,
};

use super::tests::hub_with_ttl;
use super::*;
use crate::fleet::events::FleetEvent;
use crate::provision::{Profile, ProvisionKind};

const WAIT: Duration = Duration::from_secs(20);

/// One sample payload per AdminAgent Viewer event shape (exact producer shapes, no secrets).
pub(super) fn admin_samples() -> Vec<Value> {
    vec![
        json!({ "kind": "agent", "text": "hello from the agent" }),
        json!({ "kind": "thought", "text": "thinking about workers" }),
        json!({ "kind": "tool_call", "id": "call_1", "title": "list_workers", "status": "pending" }),
        json!({ "kind": "tool_update", "id": "call_1", "title": "list_workers",
                "status": "completed", "output": null }),
        json!({ "kind": "tool_update", "id": "call_1", "title": "list_workers",
                "status": "completed", "output": "3 workers online" }),
        json!({ "kind": "status", "text": "Plan:\n1. inspect\n2. report" }),
        json!({ "kind": "config_updated",
                "status": { "backend": "claude", "model": "sonnet", "busy": false } }),
        json!({ "kind": "blocked", "title": "bash",
                "reason": "non-admin tool blocked by policy" }),
        json!({ "kind": "blocked", "title": "fs/read_text_file" }),
        json!({ "kind": "approval_request", "req_id": "req_1", "tool": "worker_shell",
                "summary": "run ls on w1", "args": { "worker_id": "w1", "command": "ls -la" },
                "required_level": "operator" }),
        json!({ "kind": "approval_resolved", "req_id": "req_1", "allowed": true,
                "by": "tk_test", "source": "web" }),
        json!({ "kind": "tool", "name": "list_workers", "summary": "list workers",
                "is_error": false }),
        json!({ "kind": "user", "text": "what is running?" }),
        json!({ "kind": "turn_start", "backend": "claude" }),
        json!({ "kind": "reset" }),
        json!({ "kind": "turn_done", "ok": true, "stop_reason": "end_turn" }),
        json!({ "kind": "turn_done", "ok": false, "error": "turn terminated unexpectedly" }),
        json!({ "kind": "error", "text": "The admin agent session was recycled." }),
    ]
}

/// Next live frame accepted by `pred`; skips others and `Lagged`.
async fn next_matching(
    rx: &mut broadcast::Receiver<MainEvent>,
    mut pred: impl FnMut(&MainEvent) -> bool,
) -> MainEvent {
    tokio::time::timeout(WAIT, async {
        loop {
            match rx.recv().await {
                Ok(ev) if pred(&ev) => return ev,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("main event stream closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for a main event")
}

fn frame_keys(ev: &MainEvent) -> BTreeSet<String> {
    serde_json::to_value(ev)
        .unwrap()
        .as_object()
        .expect("frame is an object")
        .keys()
        .cloned()
        .collect()
}

#[tokio::test]
async fn main_ring_replay_since_and_order() {
    let dir = tempfile::tempdir().unwrap();
    let (_state, hub) = hub_with_ttl(dir.path(), Some(0));
    let published = [
        ("freeze_a", json!({ "n": 1 })),
        ("freeze_b", json!({ "s": "x" })),
        ("freeze_a", json!({ "n": 3, "nested": { "k": [1, 2] } })),
        ("freeze_c", Value::Null),
        ("freeze_d", json!([1, 2, 3])),
    ];
    for (kind, payload) in &published {
        hub.publish(MainEventBody::Unknown {
            kind: (*kind).to_owned(),
            payload: payload.clone(),
        });
    }

    let (all, _rx) = hub.subscribe(None);
    assert!(
        all.windows(2).all(|w| w[0].id < w[1].id),
        "ids strictly increase"
    );
    let ours: Vec<&MainEvent> = all
        .iter()
        .filter(|e| e.kind.starts_with("freeze_"))
        .collect();
    assert_eq!(ours.len(), published.len());
    for (ev, (kind, payload)) in ours.iter().zip(&published) {
        assert_eq!(ev.kind, *kind);
        assert_eq!(&ev.payload, payload);
        assert_eq!(ev.ts_ms % 1000, 0, "ts_ms is whole seconds * 1000");
        let expected: BTreeSet<String> =
            ["id", "ts_ms", "kind", "payload"].map(String::from).into();
        assert_eq!(frame_keys(ev), expected);
    }

    // `since` is a strict `id >` cut over the whole ring.
    let cut = ours[1].id;
    let (after, _rx2) = hub.subscribe(Some(cut));
    let want: Vec<u64> = all.iter().map(|e| e.id).filter(|id| *id > cut).collect();
    assert_eq!(after.iter().map(|e| e.id).collect::<Vec<_>>(), want);
    assert!(after.iter().all(|e| e.id > cut));
    assert_eq!(
        after
            .iter()
            .filter(|e| e.kind.starts_with("freeze_"))
            .count(),
        3
    );

    // Up to date: empty backlog, then the live frame equals the ring entry.
    let last = all.last().unwrap().id;
    let (none, mut rx3) = hub.subscribe(Some(last));
    assert!(none.is_empty());
    hub.publish(MainEventBody::Unknown {
        kind: "freeze_live".into(),
        payload: json!({ "n": 9 }),
    });
    let live = next_matching(&mut rx3, |e| e.kind == "freeze_live").await;
    assert!(live.id > last);
    let (replayed, _rx4) = hub.subscribe(Some(last));
    let replayed = replayed
        .iter()
        .find(|e| e.kind == "freeze_live")
        .expect("in ring");
    assert_eq!(
        serde_json::to_value(replayed).unwrap(),
        serde_json::to_value(&live).unwrap()
    );
}

#[tokio::test]
async fn main_ring_caps_at_event_ring() {
    let dir = tempfile::tempdir().unwrap();
    let (_state, hub) = hub_with_ttl(dir.path(), Some(0));
    // No await between publishes: nothing else can interleave on the current-thread runtime.
    for n in 0..(EVENT_RING + 5) {
        hub.publish(MainEventBody::Unknown {
            kind: "freeze_cap".into(),
            payload: json!({ "n": n }),
        });
    }
    let (backlog, _rx) = hub.subscribe(None);
    assert_eq!(backlog.len(), EVENT_RING);
    assert!(backlog.iter().all(|e| e.kind == "freeze_cap"));
    assert!(backlog.windows(2).all(|w| w[0].id < w[1].id));
    let ns: Vec<u64> = backlog
        .iter()
        .map(|e| e.payload["n"].as_u64().unwrap())
        .collect();
    assert_eq!(ns.first(), Some(&5), "the oldest 5 are evicted");
    assert_eq!(ns.last(), Some(&((EVENT_RING + 4) as u64)));
    let (after, _rx2) = hub.subscribe(Some(backlog[0].id));
    assert_eq!(after.len(), EVENT_RING - 1);
}

#[tokio::test]
async fn main_publish_redacts_ring_and_live() {
    let dir = tempfile::tempdir().unwrap();
    let (_state, hub) = hub_with_ttl(dir.path(), Some(0));
    let secret = "sk-ABCDEFGHIJKLMNOPQRSTUV123456";
    let (_b, mut rx) = hub.subscribe(None);
    hub.publish(MainEventBody::Unknown {
        kind: "freeze_redact".into(),
        payload: json!({ "text": "ok", "deep": { "items": ["fine", format!("key {secret} end")] } }),
    });
    let live = next_matching(&mut rx, |e| e.kind == "freeze_redact").await;
    let (ring, _rx2) = hub.subscribe(None);
    let ringed = ring
        .iter()
        .find(|e| e.kind == "freeze_redact")
        .expect("in ring");
    for ev in [&live, ringed] {
        let text = serde_json::to_string(ev).unwrap();
        assert!(text.contains("[REDACTED]"), "{text}");
        assert!(!text.contains(secret), "{text}");
        assert_eq!(ev.payload["text"], "ok");
        assert_eq!(ev.payload["deep"]["items"][0], "fine");
    }
    assert_eq!(live.payload, ringed.payload);
}

#[tokio::test]
async fn forwarder_passes_every_admin_kind_through_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (_state, hub) = hub_with_ttl(dir.path(), Some(0));
    let (_b, mut rx) = hub.subscribe(None);
    let mut last_id = 0;
    for sample in admin_samples() {
        let kind = sample["kind"].as_str().unwrap().to_string();
        hub.agent().emit_for_test(sample.clone());
        let ev = next_matching(&mut rx, |e| e.kind == kind).await;
        assert_eq!(ev.kind, kind);
        assert_eq!(ev.payload, sample, "payload changed for {kind}");
        assert!(ev.id > last_id);
        last_id = ev.id;
        assert_eq!(ev.ts_ms % 1000, 0);
    }
    assert_eq!(hub.agent().admin_events_receiver_count(), 0);
}

fn fleet_inputs() -> Vec<FleetEvent> {
    let s = |v: &str| v.to_string();
    vec![
        FleetEvent::RmmAlert {
            event: s("worker.offline"),
            data: json!({ "worker_id": "w1" }),
            ts_ms: 1,
        },
        FleetEvent::ProvisionRequested {
            id: s("pr_1"),
            name: s("box-1"),
            kind: ProvisionKind::Worker {
                profile: Profile::Restricted,
                tags: vec![s("lab")],
            },
            origin: s("main"),
            note: s("need a box"),
            params_hash: s("abc123"),
            expires_at: 1_700_000_900,
        },
        FleetEvent::EnrollmentPending {
            worker_id: s("w2"),
            hostname: s("h"),
            os: s("linux"),
            arch: s("x86_64"),
            peer: s("127.0.0.1:1"),
            tags: vec![s("t")],
            ts_ms: 2,
        },
        FleetEvent::ProvisionResolved {
            id: s("pr_1"),
            approved: true,
            by: s("tk_test"),
            source: s("web"),
        },
        FleetEvent::WorkerApprovalRequested {
            approval_id: s("ap-1"),
            worker_id: s("w1"),
            task_id: None,
            owner: s("owner-1"),
            title: s("run ls"),
            created_ms: 1_700_000_000_123,
        },
        FleetEvent::EnrollmentResolved {
            worker_id: s("w2"),
            approved: false,
            by: s("tk_test"),
        },
        FleetEvent::WorkerApprovalRequested {
            approval_id: s("ap-2"),
            worker_id: s("w1"),
            task_id: Some(s("t-9")),
            owner: s("owner-1"),
            title: s("run pwd"),
            created_ms: 1_700_000_000_456,
        },
        FleetEvent::PairingPending {
            pair_id: s("pa_1"),
            pair_code: s("123456"),
            fingerprint: s("fp"),
            worker_name: None,
            hostname: s("h"),
            os: s("linux"),
            arch: s("x86_64"),
            peer: s("127.0.0.1:2"),
            tags: vec![],
            expires_at: 3,
            ts_ms: 4,
        },
        FleetEvent::WorkerApprovalResolved {
            approval_id: s("ap-1"),
            worker_id: s("w1"),
            allowed: false,
            by: s("tk_test"),
            source: s("telegram"),
        },
        FleetEvent::PairingResolved {
            pair_id: s("pa_1"),
            worker_id: None,
            approved: false,
            by: s("tk_test"),
            source: s("web"),
        },
    ]
}

#[tokio::test]
async fn fleet_events_forwarded_to_main_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let (state, hub) = hub_with_ttl(dir.path(), Some(0));
    let (_b, mut rx) = hub.subscribe(None);
    for ev in fleet_inputs() {
        state.emit_fleet_event(ev);
    }
    // Sentinel: the forwarder is one ordered task, so everything before it has been handled.
    state.emit_fleet_event(FleetEvent::ProvisionResolved {
        id: "sentinel".into(),
        approved: false,
        by: "x".into(),
        source: "y".into(),
    });
    let mut seen: Vec<(String, Value)> = Vec::new();
    tokio::time::timeout(WAIT, async {
        loop {
            match rx.recv().await {
                Ok(ev) if ev.payload.get("type").is_some() => {
                    let done = ev.payload["id"] == "sentinel";
                    seen.push((ev.kind, ev.payload));
                    if done {
                        break;
                    }
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for fleet frames");
    seen.pop();

    let expected: Vec<(&str, Value)> = vec![
        (
            "provision_card",
            json!({
            "type": "provision_requested", "id": "pr_1", "name": "box-1",
            "request": { "kind": "worker", "profile": "restricted", "tags": ["lab"] },
            "origin": "main", "note": "need a box", "params_hash": "abc123",
            "expires_at": 1_700_000_900u64 }),
        ),
        (
            "provision_resolved",
            json!({
            "type": "provision_resolved", "id": "pr_1", "approved": true,
            "by": "tk_test", "source": "web" }),
        ),
        (
            "worker_approval",
            json!({
            "type": "worker_approval_requested", "approval_id": "ap-1", "worker_id": "w1",
            "task_id": null, "owner": "owner-1", "title": "run ls",
            "created_ms": 1_700_000_000_123u64 }),
        ),
        (
            "worker_approval",
            json!({
            "type": "worker_approval_requested", "approval_id": "ap-2", "worker_id": "w1",
            "task_id": "t-9", "owner": "owner-1", "title": "run pwd",
            "created_ms": 1_700_000_000_456u64 }),
        ),
        (
            "worker_approval_resolved",
            json!({
            "type": "worker_approval_resolved", "approval_id": "ap-1", "worker_id": "w1",
            "allowed": false, "by": "tk_test", "source": "telegram" }),
        ),
    ];
    assert_eq!(
        seen.len(),
        expected.len(),
        "only the 4 mapped kinds reach Main: {seen:?}"
    );
    for ((kind, payload), (want_kind, want)) in seen.iter().zip(&expected) {
        assert_eq!(kind, want_kind);
        assert_eq!(payload, want);
    }
    // RmmAlert / enrollment / pairing never appear in the ring either.
    let (ring, _rx2) = hub.subscribe(None);
    for name in [
        "rmm_alert",
        "enrollment_pending",
        "enrollment_resolved",
        "pairing_pending",
        "pairing_resolved",
    ] {
        assert!(
            !ring
                .iter()
                .any(|e| e.kind == name || e.payload["type"] == name),
            "{name}"
        );
    }
    assert_eq!(hub.agent().admin_events_receiver_count(), 0);
}

#[tokio::test]
async fn main_hub_never_subscribes_admin_events_tx() {
    let dir = tempfile::tempdir().unwrap();
    let (state, hub) = hub_with_ttl(dir.path(), Some(0));
    assert_eq!(
        hub.agent().admin_events_receiver_count(),
        0,
        "after construction"
    );
    let (_backlog, mut rx) = hub.subscribe(None);
    assert_eq!(
        hub.agent().admin_events_receiver_count(),
        0,
        "after subscribe(None)"
    );
    hub.agent()
        .emit_for_test(json!({ "kind": "status", "text": "probe" }));
    state.emit_fleet_event(FleetEvent::ProvisionResolved {
        id: "probe".into(),
        approved: true,
        by: "b".into(),
        source: "s".into(),
    });
    next_matching(&mut rx, |e| e.kind == "status").await;
    next_matching(&mut rx, |e| e.kind == "provision_resolved").await;
    assert_eq!(
        hub.agent().admin_events_receiver_count(),
        0,
        "with a live Main receiver"
    );
    drop(rx);
    assert_eq!(
        hub.agent().admin_events_receiver_count(),
        0,
        "after the receiver is dropped"
    );
}

#[test]
fn typed_hub_payloads_match_frozen_json() {
    // ModeChanged: Display must equal the serde form the old `json!` literal produced.
    assert_eq!(MainApprovalMode::AutoSafe.to_string(), "auto-safe");
    assert_eq!(
        serde_json::to_value(MainApprovalMode::AutoSafe).unwrap(),
        json!("auto-safe")
    );
    let mode = MainEventBody::ModeChanged(ModeChangedPayload {
        approval_mode: "auto-safe".into(),
    });
    assert_eq!(mode.kind(), "mode_changed");
    assert_eq!(mode.to_payload(), json!({ "approval_mode": "auto-safe" }));

    // Compacted: `idle_secs` is always present (null when None).
    let compacted = MainEventBody::Compacted(CompactedPayload {
        turns: 3,
        chars: 1200,
        reason: "stale".into(),
        idle_secs: Some(90),
    });
    assert_eq!(compacted.kind(), "compacted");
    assert_eq!(
        compacted.to_payload(),
        json!({ "turns": 3, "chars": 1200, "reason": "stale", "idle_secs": 90 })
    );
    let compacted_none = MainEventBody::Compacted(CompactedPayload {
        turns: 3,
        chars: 1200,
        reason: "stale".into(),
        idle_secs: None,
    });
    assert_eq!(
        compacted_none.to_payload(),
        json!({ "turns": 3, "chars": 1200, "reason": "stale", "idle_secs": null })
    );

    // QueueUpdated
    let queue = MainEventBody::QueueUpdated(QueueUpdatedPayload {
        queued: 1,
        items: vec![json!({ "id": 1, "text": "x" })],
    });
    assert_eq!(queue.kind(), "queue_updated");
    assert_eq!(
        queue.to_payload(),
        json!({ "queued": 1, "items": [{ "id": 1, "text": "x" }] })
    );

    // AskHuman (tool ask): no `handoff_id` key; `ask` equals the old `ToolAsk` serialization.
    let ask = MainEventBody::AskHuman(AskHumanPayload {
        handoff_id: None,
        ask: AskView {
            ask_id: "ask-1".into(),
            question: "ok?".into(),
            options: vec!["y".into(), "n".into()],
            expires_at: 10,
        },
    });
    assert_eq!(ask.kind(), "ask_human");
    let ask_payload = ask.to_payload();
    assert_eq!(
        ask_payload,
        json!({ "ask": {
            "ask_id": "ask-1",
            "question": "ok?",
            "options": ["y", "n"],
            "expires_at": 10
        } })
    );
    assert!(ask_payload.get("handoff_id").is_none());
    let tool_ask = ToolAsk {
        ask_id: "ask-1".into(),
        question: "ok?".into(),
        options: vec!["y".into(), "n".into()],
        expires_at: 10,
    };
    assert_eq!(serde_json::to_value(tool_ask).unwrap(), ask_payload["ask"]);

    // AskResolved
    let resolved = MainEventBody::AskResolved(AskResolvedPayload {
        ask_id: "ask-1".into(),
    });
    assert_eq!(resolved.kind(), "ask_resolved");
    assert_eq!(resolved.to_payload(), json!({ "ask_id": "ask-1" }));
}
