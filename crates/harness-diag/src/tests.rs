use std::fmt;

use tracing::Dispatch;
use tracing::dispatcher::with_default;
use tracing_subscriber::layer::SubscriberExt;

use super::*;

fn setup(cfg: DiagConfig) -> (Dispatch, Diag) {
    let (layer, diag) = build_layer(cfg).unwrap();
    (
        Dispatch::new(tracing_subscriber::registry().with(layer)),
        diag,
    )
}

fn all(diag: &Diag) -> Vec<Arc<LogRecord>> {
    diag.store.query(&LogQuery::default())
}

fn messages(records: &[Arc<LogRecord>]) -> Vec<&str> {
    records.iter().map(|r| r.message.as_str()).collect()
}

#[test]
fn ring_evicts_by_record_count() {
    let (dispatch, diag) = setup(DiagConfig {
        ring_records: 3,
        ..DiagConfig::default()
    });
    with_default(&dispatch, || {
        for i in 0..5 {
            tracing::info!("m{i}");
        }
    });
    let records = all(&diag);
    assert_eq!(messages(&records), ["m2", "m3", "m4"]);
    assert_eq!(diag.store.get(records[1].seq).unwrap().message, "m3");
    assert!(diag.store.get(1).is_none());
    let stats = diag.store.stats();
    assert_eq!((stats.total, stats.ring_len), (5, 3));
    assert_eq!(stats.by_level[&LogLevel::Info], 5);

    diag.store.clear();
    let stats = diag.store.stats();
    assert_eq!((stats.total, stats.ring_len, stats.ring_bytes), (5, 0, 0));
}

#[test]
fn ring_evicts_by_byte_budget() {
    let (dispatch, diag) = setup(DiagConfig {
        ring_bytes: 4000,
        ..DiagConfig::default()
    });
    with_default(&dispatch, || {
        for i in 0..20 {
            tracing::info!("{i:02} {}", "x".repeat(500));
        }
    });
    let stats = diag.store.stats();
    assert!(stats.ring_bytes <= 4000, "{stats:?}");
    assert!(stats.ring_len > 0 && stats.ring_len < 8, "{stats:?}");
    assert!(all(&diag).last().unwrap().message.starts_with("19 "));
}

#[test]
fn query_filters_level_target_grep_tab_since_and_limit() {
    let (dispatch, diag) = setup(DiagConfig {
        capture: "trace".into(),
        ..DiagConfig::default()
    });
    with_default(&dispatch, || {
        tracing::error!(target: "mh::net", "Connect FAILED");
        tracing::warn!(target: "mh::network", peer = "alpha", "slow");
        let span = tracing::info_span!("turn", tab = 2u64);
        let _enter = span.enter();
        tracing::debug!(target: "mh::net::tls", "handshake");
        tracing::trace!(target: "other", "noise");
    });
    let run = |query: LogQuery| {
        diag.store
            .query(&query)
            .iter()
            .map(|r| r.message.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        run(LogQuery {
            min_level: Some(LogLevel::Warn),
            ..Default::default()
        }),
        ["Connect FAILED", "slow"]
    );
    assert_eq!(
        run(LogQuery {
            targets: vec!["mh::net".into()],
            ..Default::default()
        }),
        ["Connect FAILED", "handshake"]
    );
    for (needle, hit) in [("failed", "Connect FAILED"), ("ALPHA", "slow")] {
        assert_eq!(
            run(LogQuery {
                grep: Some(needle.into()),
                ..Default::default()
            }),
            [hit]
        );
    }
    assert_eq!(
        run(LogQuery {
            tab: Some(2),
            ..Default::default()
        }),
        ["handshake", "noise"]
    );
    assert_eq!(
        run(LogQuery {
            limit: Some(2),
            ..Default::default()
        }),
        ["handshake", "noise"]
    );
    assert!(
        run(LogQuery {
            since_ms: Some(u64::MAX),
            ..Default::default()
        })
        .is_empty()
    );
    assert_eq!(all(&diag)[2].scope.as_deref(), Some("turn"));
}

#[test]
fn redacts_sensitive_keys_and_secret_text() {
    let (dispatch, diag) = setup(DiagConfig::default());
    let mut rx = diag.store.subscribe();
    with_default(&dispatch, || {
        tracing::info!(
            token = "v-token",
            client_secret = "v-secret",
            Password = "v-password",
            passwd = "v-passwd",
            authorization = "v-authz",
            api_key = "v-apikey",
            "api-key" = "v-apidash",
            set_cookie = "v-cookie",
            BEARER = 12345,
            header = "Bearer v-header.abc",
            "request password=v-inline\nsk-0123456789abcdef\n\u{1b}[31mmht_0123456789abcdef\u{1b}[0m"
        );
    });
    let record = rx.try_recv().unwrap();
    let json = serde_json::to_string(record.as_ref()).unwrap();
    for leaked in [
        "v-token",
        "v-secret",
        "v-password",
        "v-passwd",
        "v-authz",
        "v-apikey",
        "v-apidash",
        "v-cookie",
        "v-header",
        "v-inline",
        "0123456789abcdef",
    ] {
        assert!(!json.contains(leaked), "leaked {leaked}: {json}");
    }
    assert_eq!(record.fields["BEARER"], "[REDACTED]");
    assert_eq!(record.fields["api-key"], "[REDACTED]");
    assert_eq!(record.fields["header"], "Bearer [REDACTED]");
    assert_eq!(
        record.message,
        "request password=[REDACTED]⏎[REDACTED]⏎[REDACTED]"
    );
}

#[test]
fn keeps_token_counters_but_redacts_token_credentials() {
    let (dispatch, diag) = setup(DiagConfig::default());
    with_default(&dispatch, || {
        tracing::info!(
            max_tokens = 100,
            prompt_tokens = 7,
            output_tokens = 9,
            access_token = "v-access",
            auth_tokens = "v-list",
            "usage"
        );
    });
    let fields = &all(&diag)[0].fields;
    assert_eq!(fields["max_tokens"], "100");
    assert_eq!(fields["prompt_tokens"], "7");
    assert_eq!(fields["output_tokens"], "9");
    assert_eq!(fields["access_token"], "[REDACTED]");
    assert_eq!(fields["auth_tokens"], "[REDACTED]");
}

#[test]
fn caps_messages_and_strips_control_characters() {
    let (dispatch, diag) = setup(DiagConfig {
        msg_max: 32,
        ..DiagConfig::default()
    });
    with_default(&dispatch, || {
        tracing::info!("a\tb\r\nc\u{7}\u{0}d");
        tracing::info!(big = %"é".repeat(10_000), "{}", "é".repeat(10_000));
        // A token straddling the cap must not survive in part.
        tracing::info!("{} sk-0123456789abcdefghij", "p".repeat(20));
    });
    let records = all(&diag);
    assert_eq!(records[0].message, "a\tb⏎cd");
    for text in [&records[1].message, &records[1].fields["big"]] {
        assert!(text.len() <= 32 && text.ends_with('…'), "{text}");
    }
    assert!(
        !records[2].message.contains("sk-"),
        "{}",
        records[2].message
    );
}

struct PanicsWhileFormatting;

impl fmt::Debug for PanicsWhileFormatting {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("formatting panic (expected by test)");
    }
}

#[test]
fn panics_while_formatting_are_contained() {
    let (dispatch, diag) = setup(DiagConfig::default());
    with_default(&dispatch, || {
        tracing::info!(value = ?PanicsWhileFormatting, "lost");
        tracing::info!("still working");
    });
    assert_eq!(messages(&all(&diag)), ["still working"]);
    assert_eq!(diag.store.stats().dropped_panic, 1);
}

#[test]
fn capture_handle_reloads_filter() {
    let (dispatch, diag) = setup(DiagConfig::default());
    assert_eq!(diag.capture.current(), DEFAULT_CAPTURE);
    let emit = |round: u8| {
        tracing::debug!(target: "mh::x", "mh {round}");
        tracing::debug!(target: "dep", "dep {round}");
    };
    with_default(&dispatch, || {
        emit(1);
        diag.capture.set(" warn , dep=debug ").unwrap();
        assert_eq!(diag.capture.current(), "warn,dep=debug");
        emit(2);
        assert!(diag.capture.set("mh=loud").is_err());
        assert!(diag.capture.set("  ").is_err());
        assert_eq!(diag.capture.current(), "warn,dep=debug");
        emit(3);
    });
    assert_eq!(messages(&all(&diag)), ["mh 1", "dep 2", "dep 3"]);
}

#[test]
fn exports_jsonl_and_text() {
    let (dispatch, diag) = setup(DiagConfig::default());
    with_default(&dispatch, || {
        tracing::warn!(target: "mh::x", code = 7, "boom");
        tracing::info!(target: "mh::x", "fine");
    });
    let mut jsonl = Vec::new();
    let n = diag
        .store
        .export(&LogQuery::default(), &mut jsonl, ExportFmt::Jsonl)
        .unwrap();
    assert_eq!(n, 2);
    let parsed: Vec<LogRecord> = String::from_utf8(jsonl)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(parsed[0], *all(&diag)[0]);

    let mut text = Vec::new();
    let query = LogQuery {
        min_level: Some(LogLevel::Warn),
        ..Default::default()
    };
    diag.store
        .export(&query, &mut text, ExportFmt::Text)
        .unwrap();
    let text = String::from_utf8(text).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.contains(" WARN  mh::x: boom code=7 ("), "{text}");
    assert_eq!(
        store::format_utc(1_709_210_096_789),
        "2024-02-29T12:34:56.789Z"
    );
}

#[test]
fn panic_hook_records_redacted_panic() {
    let (_dispatch, diag) = setup(DiagConfig::default());
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&ran);
    install_panic_hook(diag.store.clone(), move || {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let caught = std::panic::catch_unwind(|| panic!("hook test password=hunter2"));
    assert!(caught.is_err());
    assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    let records = diag.store.query(&LogQuery {
        grep: Some("hook test".into()),
        ..Default::default()
    });
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].target, "mh::panic");
    assert!(records[0].message.contains("password=[REDACTED]"));
}
