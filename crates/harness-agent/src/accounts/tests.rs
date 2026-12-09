use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use harness_core::error::{FetchFailure, FetchOutcome};
use tempfile::TempDir;

use super::AccountBackend::{Agy, Claude};
use super::isolation::build_plan;
use super::router::AccountStrategy::{Failover, HighestQuota, LeastLoaded, RoundRobin};
use super::router::{FamilyHealth, bind_session, family_health, select};
use super::usage::{
    AccountUsage, QuotaBucket, QuotaSnapshot, UsageWindow, account_needs_refresh,
    claude_usage_outcome, format_account_usage_text, format_quota_bar, format_reset_in,
    is_quota_error, load_quota_snapshots, note_failure, parse_agy_usage_tsv,
    parse_claude_oauth_usage_json, parse_deepseek_balance_json, parse_reset_time, quota_score,
    quota_view, record_at, refresh_idle_accounts, refresh_quota_cache, seed_quota,
    store_quota_snapshot, usage_report, windows_at, with_cached_fallback,
};
use super::{
    Account, AccountBackend, AccountStore, DEFAULT_PRIORITY, now_secs, validate_name,
    validate_priority,
};
use crate::acp::TokenUsage;
use crate::config::BackendPreset;
use crate::tools::subagent_pool::PoolKey;

const NOW: u64 = 1_790_000_000;
const DAY: u64 = 86_400;

fn temp_store() -> (TempDir, AccountStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = AccountStore::open(dir.path().join("accounts"));
    (dir, store)
}

fn enabled(store: &AccountStore, name: &str, backend: AccountBackend) -> Account {
    store.add(name, backend, BTreeSet::new()).expect("add");
    store.set_enabled(name, true).expect("enable");
    store.get(name).expect("get").expect("exists")
}

fn tokens(input: u64) -> Option<TokenUsage> {
    Some(TokenUsage {
        input,
        ..TokenUsage::default()
    })
}

fn claude_pick(store: &AccountStore, strategy: super::AccountStrategy) -> String {
    select(store, BackendPreset::Claude, None, None, strategy, &[])
        .expect("select")
        .account
        .expect("account")
        .name
}

#[test]
fn names_and_tags_are_validated() {
    for ok in ["a", "work-1", "x_y", "0abc"] {
        assert!(validate_name(ok).is_ok(), "{ok}");
    }
    for bad in ["", "Work", "default", "tag", "all", "../x", "-x", "a.b"] {
        assert!(validate_name(bad).is_err(), "{bad}");
    }
    let long = "a".repeat(33);
    assert!(validate_name(&long).is_err());

    let (_dir, store) = temp_store();
    let tags = |n: usize| {
        (0..n)
            .map(|i| format!("t{i}"))
            .collect::<BTreeSet<String>>()
    };
    store.add("tagged", Claude, tags(16)).expect("16 tags");
    assert!(store.add("too-many", Claude, tags(17)).is_err());
    assert!(
        store
            .add("bad-tag", Claude, BTreeSet::from(["Bad".to_string()]))
            .is_err()
    );
    assert!(store.add("../escape", Claude, BTreeSet::new()).is_err());
}

#[test]
fn missing_store_lists_empty() {
    let (_dir, store) = temp_store();
    assert!(store.list().expect("list").is_empty());
    assert!(store.summaries().expect("summaries").is_empty());
}

#[cfg(unix)]
#[test]
fn store_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, store) = temp_store();
    store.add("work", Claude, BTreeSet::new()).expect("add");
    let mode =
        |path: &std::path::Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode(store.root()), 0o700);
    assert_eq!(mode(&store.home("work")), 0o700);
    assert_eq!(mode(&store.root().join("registry.json")), 0o600);
}

#[cfg(unix)]
#[test]
fn too_open_store_is_rejected() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, store) = temp_store();
    store.add("a", Claude, BTreeSet::new()).expect("add");
    fs::set_permissions(store.root(), fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(store.list().is_err());
    assert!(store.add("b", Claude, BTreeSet::new()).is_err());
}

#[test]
fn corrupt_registry_is_an_error_not_an_empty_list() {
    let (_dir, store) = temp_store();
    store.add("a", Claude, BTreeSet::new()).expect("add");
    fs::write(store.root().join("registry.json"), "{ not json").expect("write");
    assert!(store.list().is_err());
    assert!(store.add("b", Claude, BTreeSet::new()).is_err());
}

#[test]
fn strategies_pick_accounts() {
    let (_dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    assert_eq!(claude_pick(&store, Failover), "a");

    let first = select(&store, BackendPreset::Claude, None, None, LeastLoaded, &[]).expect("first");
    assert_eq!(first.account.as_ref().map(|a| a.name.as_str()), Some("a"));
    let second =
        select(&store, BackendPreset::Claude, None, None, LeastLoaded, &[]).expect("second");
    assert_eq!(second.account.as_ref().map(|a| a.name.as_str()), Some("b"));
    drop(first);
    assert_eq!(claude_pick(&store, LeastLoaded), "a");
    drop(second);

    record_at(&store, "a", now_secs(), tokens(500), None).expect("usage a");
    record_at(&store, "b", now_secs(), tokens(10), None).expect("usage b");
    assert_eq!(claude_pick(&store, LeastLoaded), "c");

    let rotation: Vec<String> = (0..4).map(|_| claude_pick(&store, RoundRobin)).collect();
    assert_eq!(rotation, ["a", "b", "c", "a"]);
}

#[test]
fn cooldowns_and_exclusions_skip_accounts() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    enabled(&store, "c", Claude);
    note_failure(&store, "a", "rate limit, retry-after: 600");
    assert_eq!(claude_pick(&store, Failover), "b");
    let excluded = select(
        &store,
        BackendPreset::Claude,
        None,
        None,
        Failover,
        &["b".to_string()],
    )
    .expect("select");
    assert_eq!(excluded.account.map(|a| a.name), Some("c".to_string()));
}

#[test]
fn all_cooled_error_names_the_earliest_reset() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    note_failure(&store, "a", "rate limit, retry-after: 600");
    note_failure(&store, "b", "rate limit, retry-after: 3000");
    let err = select(&store, BackendPreset::Claude, None, None, Failover, &[])
        .expect_err("all cooling")
        .to_string();
    assert!(err.contains("earliest cooldown reset at unix"), "{err}");
}

#[test]
fn quota_failures_cool_down_without_shortening() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    note_failure(&store, "a", "rate limit, retry-after: 600");
    let first = store.summaries().expect("summaries")[0]
        .cooldown_until
        .expect("cooldown");
    note_failure(&store, "a", "rate limit, retry-after: 60");
    let second = store.summaries().expect("summaries")[0]
        .cooldown_until
        .expect("cooldown");
    assert_eq!(first, second);

    note_failure(&store, "a", "connection reset");
    assert_eq!(
        store.summaries().expect("summaries")[0].cooldown_until,
        Some(first)
    );

    store.remove("a").expect("remove");
    enabled(&store, "a", Claude);
    assert_eq!(
        store.summaries().expect("summaries")[0].cooldown_until,
        None
    );
}

#[test]
fn pinned_accounts_are_strict() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    store.add("off", Claude, BTreeSet::new()).expect("add");
    assert!(
        select(
            &store,
            BackendPreset::Claude,
            Some("off"),
            None,
            Failover,
            &[]
        )
        .is_err()
    );
    assert!(
        select(
            &store,
            BackendPreset::Claude,
            Some("missing"),
            None,
            Failover,
            &[]
        )
        .is_err()
    );
    assert!(select(&store, BackendPreset::Agy, Some("a"), None, Failover, &[]).is_err());
    assert!(
        select(
            &store,
            BackendPreset::OpenCode,
            Some("a"),
            None,
            Failover,
            &[]
        )
        .is_err()
    );
    let pinned = select(
        &store,
        BackendPreset::Claude,
        Some("a"),
        None,
        Failover,
        &[],
    )
    .expect("pinned");
    assert_eq!(pinned.account.map(|a| a.name), Some("a".to_string()));
}

#[test]
fn no_accounts_means_default_launch() {
    let (_dir, store) = temp_store();
    let claude = select(&store, BackendPreset::Claude, None, None, Failover, &[]).expect("select");
    assert!(claude.account.is_none() && claude.lease.is_none());
    let opencode =
        select(&store, BackendPreset::OpenCode, None, None, Failover, &[]).expect("select");
    assert!(opencode.account.is_none() && opencode.lease.is_none());
}

#[test]
fn bound_sessions_stay_on_their_account() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    bind_session(&store, "s1", "b").expect("bind");
    note_failure(&store, "b", "rate limit, retry-after: 600");

    let resumed = select(
        &store,
        BackendPreset::Claude,
        None,
        Some("s1"),
        Failover,
        &[],
    )
    .expect("resume");
    assert_eq!(resumed.account.map(|a| a.name), Some("b".to_string()));
    assert!(
        select(
            &store,
            BackendPreset::Claude,
            Some("a"),
            Some("s1"),
            Failover,
            &[]
        )
        .is_err()
    );
    assert!(
        select(
            &store,
            BackendPreset::Claude,
            Some("b"),
            Some("s1"),
            Failover,
            &[]
        )
        .is_ok()
    );

    store.remove("b").expect("remove");
    assert!(
        select(
            &store,
            BackendPreset::Claude,
            None,
            Some("s1"),
            Failover,
            &[]
        )
        .is_err()
    );
}

#[test]
fn claude_plan_isolates_home_and_env() {
    let (dir, store) = temp_store();
    let account = enabled(&store, "work", Claude);
    let user_home = dir.path().join("home");
    let home = store.home("work").to_str().expect("utf8").to_string();
    let root = store.root().to_str().expect("utf8").to_string();
    let claude_dir = user_home
        .join(".claude")
        .to_str()
        .expect("utf8")
        .to_string();

    let plan = build_plan(
        &store,
        Some(&account),
        Some(&user_home),
        "claude".to_string(),
        vec!["x".to_string()],
        true,
    )
    .expect("plan");
    assert_eq!(plan.program, "bwrap");
    assert!(
        plan.args
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == root)
    );
    assert!(
        plan.args
            .windows(3)
            .any(|w| w[0] == "--bind" && w[1] == home && w[2] == home)
    );
    assert!(
        plan.args
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == claude_dir)
    );
    let tail: Vec<&str> = plan.args[plan.args.len() - 3..]
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(tail, ["--", "claude", "x"]);
    assert!(
        plan.env_set
            .contains(&("CLAUDE_CONFIG_DIR".to_string(), home.clone()))
    );
    assert!(
        plan.env_set
            .contains(&("MH_ACCOUNT".to_string(), "work".to_string()))
    );
    assert!(plan.env_remove.contains(&"ANTHROPIC_API_KEY"));
    assert_eq!(plan.label_program, "claude");
    assert_eq!(plan.label_args, ["x"]);

    let plain = build_plan(
        &store,
        Some(&account),
        Some(&user_home),
        "claude".to_string(),
        vec!["x".to_string()],
        false,
    )
    .expect("plan");
    assert_eq!(plain.program, "claude");
    assert_eq!(plain.args, ["x"]);
    assert!(
        plain
            .env_set
            .contains(&("CLAUDE_CONFIG_DIR".to_string(), home))
    );
}

#[test]
fn agy_requires_bwrap_and_binds_over_tmpfs() {
    let (dir, store) = temp_store();
    let account = enabled(&store, "g", Agy);
    let user_home = dir.path().join("home");
    let no_bwrap = build_plan(
        &store,
        Some(&account),
        Some(&user_home),
        "agy".to_string(),
        Vec::new(),
        false,
    );
    assert!(no_bwrap.is_err());

    let plan = build_plan(
        &store,
        Some(&account),
        Some(&user_home),
        "agy".to_string(),
        Vec::new(),
        true,
    )
    .expect("plan");
    let home = store.home("g").to_str().expect("utf8").to_string();
    let root = store.root().to_str().expect("utf8").to_string();
    let gemini = user_home
        .join(".gemini")
        .to_str()
        .expect("utf8")
        .to_string();
    let tmpfs = plan
        .args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == root)
        .expect("tmpfs");
    let bind = plan
        .args
        .windows(3)
        .position(|w| w[0] == "--bind" && w[1] == home && w[2] == gemini)
        .expect("bind");
    assert!(tmpfs < bind);
    assert!(plan.env_remove.contains(&"GEMINI_API_KEY"));
}

#[test]
fn unaccounted_launch_is_unchanged_without_accounts() {
    let (_dir, store) = temp_store();
    let plan = build_plan(
        &store,
        None,
        None,
        "claude".to_string(),
        vec!["x".to_string()],
        true,
    )
    .expect("plan");
    assert_eq!(plan.program, "claude");
    assert_eq!(plan.args, ["x"]);
    assert!(plan.env_set.is_empty() && plan.env_remove.is_empty());

    enabled(&store, "a", Claude);
    let wrapped =
        build_plan(&store, None, None, "claude".to_string(), Vec::new(), true).expect("plan");
    assert_eq!(wrapped.program, "bwrap");
    assert_eq!(wrapped.label_program, "claude");
}

#[test]
fn reset_times_are_parsed() {
    let cases = [
        ("retry-after: 30", Some(NOW + 30)),
        ("Retry after 45 seconds", Some(NOW + 45)),
        ("try again in 5m", Some(NOW + 300)),
        ("try again in 2h", Some(NOW + 7200)),
        ("please try again in 30 minutes", Some(NOW + 1800)),
        ("try again in 10 seconds", Some(NOW + 10)),
        ("try again in 5", None),
        ("resets at 2026-12-09T10:00:00Z", Some(1_796_810_400)),
        ("resets 2026-12-09T10:00+01:00", Some(1_796_806_800)),
        ("2026-01-01T00:00:00Z", None),
        ("reset at 1790003600", Some(1_790_003_600)),
        ("reset at 1790003600000", Some(1_790_003_600)),
        ("reset at 1796810400", None),
        ("reset at 1800000000000", None),
        ("try again in 500ms", None),
        ("retry after 5 minutes", Some(NOW + 300)),
        ("something went wrong", None),
    ];
    for (text, expected) in cases {
        assert_eq!(parse_reset_time(text, NOW), expected, "{text}");
    }
}

#[test]
fn quota_errors_are_recognised() {
    for text in [
        "Rate limit exceeded",
        "rate_limit_error",
        "You hit your limit",
        "HTTP 429 Too Many Requests",
        "error 429",
        "request failed with status 429",
        "http 429",
        "429 Too Many",
        "{\"code\": 429}",
        "RESOURCE_EXHAUSTED",
        "quota exceeded",
        "Your credit balance is too low",
    ] {
        assert!(is_quota_error(text), "{text}");
    }
    for text in [
        "disk quota exceeded",
        "port 4290 unavailable",
        "connection reset by peer",
        "x429y",
        "error at src/main.rs line 429",
        "src/lib.rs:429: unexpected token",
        "read 429 bytes",
    ] {
        assert!(!is_quota_error(text), "{text}");
    }
}

#[test]
fn usage_windows_and_pruning() {
    let (_dir, store) = temp_store();
    record_at(&store, "a", NOW - 8 * DAY, tokens(1000), Some(0.5)).expect("record");
    record_at(&store, "a", NOW - 3 * DAY, tokens(10), None).expect("record");
    record_at(&store, "a", NOW - 10 * 3600, tokens(100), None).expect("record");
    record_at(&store, "a", NOW - 4 * 3600, tokens(1), Some(0.25)).expect("record");
    record_at(&store, "a", NOW, None, Some(f64::NAN)).expect("record");

    let [h5, h24, d7] = windows_at(&store, "a", NOW).expect("windows");
    assert_eq!((h5.turns, h5.input), (2, 1));
    assert_eq!((h24.turns, h24.input), (3, 101));
    assert_eq!((d7.turns, d7.input), (4, 111));
    assert!((d7.cost_usd - 0.25).abs() < 1e-9);

    let old_hour = (NOW - 8 * DAY) / 3600;
    let raw = fs::read_to_string(store.root().join("usage.json")).expect("usage file");
    assert!(
        !raw.contains(&old_hour.to_string()),
        "old bucket was not pruned"
    );
}

#[tokio::test]
async fn usage_report_lists_turns_and_rejects_unknown_accounts() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    record_at(&store, "a", now_secs(), tokens(7), None).expect("record");
    let report = usage_report(&store, None).await.expect("report");
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].last_5h.turns, 1);
    assert!(report[0].native.is_none());
    assert!(usage_report(&store, Some("missing")).await.is_err());
}

#[test]
fn agy_tsv_is_parsed_into_ordered_buckets() {
    let raw = "Gemini Models\tWeekly Limit Remaining\t24%\t2026-12-12T21:54:19Z\n\
Gemini Models\tFive Hour Limit Remaining\t95%\t2026-12-09T12:06:14Z\n\
Claude and GPT models\tWeekly Limit Remaining\t0%\t2026-12-10T16:53:14Z\n\
Claude and GPT models\tFive Hour Limit Remaining\tdisabled\t\n\
garbage line\n";
    let q = parse_agy_usage_tsv(raw);
    let labels: Vec<&str> = q.iter().map(|b| b.label.as_str()).collect();
    assert_eq!(
        labels,
        ["Gemini 5h", "Gemini 7d", "Claude/GPT 5h", "Claude/GPT 7d"]
    );
    assert_eq!(q[0].remaining_pct, Some(95.0));
    assert_eq!(q[0].resets_at.as_deref(), Some("2026-12-09T12:06:14Z"));
    assert!(q[2].disabled);
    assert_eq!(q[2].remaining_pct, None);
    assert_eq!(q[2].resets_at, None);
    assert_eq!(q[3].remaining_pct, Some(0.0));
}

#[test]
fn claude_oauth_json_is_parsed() {
    let v = serde_json::json!({
        "five_hour": {"utilization": 0.0, "resets_at": "2026-12-09T20:00:00+00:00"},
        "seven_day": {"utilization": 11.0, "resets_at": "2026-12-15T00:00:00Z"},
        "seven_day_sonnet": null,
        "seven_day_opus": {"utilization": 130.0, "resets_at": null}
    });
    let q = parse_claude_oauth_usage_json(&v);
    let labels: Vec<&str> = q.iter().map(|b| b.label.as_str()).collect();
    assert_eq!(labels, ["5h", "7d", "Opus 7d"]);
    assert_eq!(q[0].remaining_pct, Some(100.0));
    assert_eq!(q[1].remaining_pct, Some(89.0));
    assert_eq!(q[2].remaining_pct, Some(0.0));
    assert_eq!(q[2].resets_at, None);
    assert!(parse_claude_oauth_usage_json(&serde_json::json!({})).is_empty());
}

#[test]
fn claude_usage_responses_are_classified() {
    let unavailable = FetchOutcome::Unavailable;
    assert_eq!(
        claude_usage_outcome(Ok((401, Vec::new()))),
        unavailable(FetchFailure::Unauthorized)
    );
    assert_eq!(
        claude_usage_outcome(Ok((429, Vec::new()))),
        unavailable(FetchFailure::RateLimited {
            retry_after_secs: None
        })
    );
    assert_eq!(
        claude_usage_outcome(Ok((503, Vec::new()))),
        unavailable(FetchFailure::Http(503))
    );
    assert_eq!(
        claude_usage_outcome(Ok((200, b"not json".to_vec()))),
        unavailable(FetchFailure::Parse)
    );
    assert_eq!(
        claude_usage_outcome(Err(FetchFailure::Timeout)),
        unavailable(FetchFailure::Timeout)
    );
}

#[test]
fn quota_note_explains_missing_and_cached_buckets() {
    let bucket = QuotaBucket {
        label: "5h".to_string(),
        remaining_pct: Some(50.0),
        resets_at: None,
        disabled: false,
        detail: None,
    };
    let failed = || FetchOutcome::Unavailable(FetchFailure::Http(429));

    let (buckets, note) = quota_view(with_cached_fallback(failed(), None, NOW));
    assert!(buckets.is_empty());
    assert_eq!(note.as_deref(), Some("unavailable (http_429)"));

    let snapshot = QuotaSnapshot {
        fetched_at: NOW - 600,
        buckets: vec![bucket.clone()],
    };
    let (buckets, note) = quota_view(with_cached_fallback(failed(), Some(&snapshot), NOW));
    assert_eq!(buckets, [bucket]);
    assert_eq!(note.as_deref(), Some("stale (10m · http_429)"));

    let row = AccountUsage {
        name: "efe".to_string(),
        backend: Claude,
        enabled: true,
        tags: BTreeSet::new(),
        last_5h: UsageWindow::default(),
        day: UsageWindow::default(),
        week: UsageWindow::default(),
        cooldown_until: None,
        native: None,
        quotas: buckets,
        provider_label: None,
        priority: DEFAULT_PRIORITY,
        quota_note: note,
    };
    let text = format_account_usage_text(&[row], NOW);
    assert!(
        text.contains("\n  quota: stale (10m · http_429)\n"),
        "{text}"
    );
}

#[tokio::test]
async fn usage_report_notes_missing_claude_credentials() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    let report = usage_report(&store, Some("a")).await.expect("report");
    assert_eq!(
        report[0].quota_note.as_deref(),
        Some("quota unavailable: no_credentials")
    );
}

#[test]
fn reset_in_and_bar_format() {
    // 2026-12-09T12:00:00Z
    let now = 1_796_817_600;
    assert_eq!(
        format_reset_in("2026-12-15T09:00:00Z", now).as_deref(),
        Some("5d 21h")
    );
    assert_eq!(
        format_reset_in("2026-12-09T14:30:00+00:00", now).as_deref(),
        Some("2h 30m")
    );
    assert_eq!(
        format_reset_in("2026-12-09T12:10:00Z", now).as_deref(),
        Some("10m")
    );
    assert_eq!(format_reset_in("2026-12-09T11:00:00Z", now), None);
    assert_eq!(format_reset_in("nonsense", now), None);
    assert_eq!(format_quota_bar(100.0), "[██████████]");
    assert_eq!(format_quota_bar(89.0), "[█████████░]");
    assert_eq!(format_quota_bar(0.0), "[░░░░░░░░░░]");
}

#[test]
fn account_usage_text_is_aligned() {
    let now = 1_796_817_600;
    let bucket = |label: &str, pct: Option<f64>, reset: Option<&str>, disabled| QuotaBucket {
        label: label.to_string(),
        remaining_pct: pct,
        resets_at: reset.map(str::to_string),
        disabled,
        detail: None,
    };
    let row = AccountUsage {
        name: "efe".to_string(),
        backend: Claude,
        enabled: true,
        tags: BTreeSet::new(),
        last_5h: UsageWindow::default(),
        day: UsageWindow::default(),
        week: UsageWindow::default(),
        cooldown_until: Some(now + 600),
        native: None,
        quotas: vec![
            bucket("5h", Some(100.0), None, false),
            bucket("7d", Some(89.0), Some("2026-12-15T09:00:00Z"), false),
            bucket("Claude/GPT 5h", None, None, true),
        ],
        provider_label: None,
        priority: DEFAULT_PRIORITY,
        quota_note: None,
    };
    let text = format_account_usage_text(&[row], now);
    let expected = concat!(
        "efe (claude) [enabled]\n",
        "  5h Limit          [██████████] 100% left\n",
        "  7d Limit          [█████████░]  89% left  (resets in 5d 21h)\n",
        "  Claude/GPT 5h     disabled\n",
        "  Local             5h: 0t/$0.00 · 24h: 0t/$0.00 · 7d: 0t/$0.00\n",
        "  Cooldown          rate-limited, resets in 10m\n",
    );
    assert_eq!(text, expected);
}

fn deepseek_usd(is_available: bool) -> serde_json::Value {
    serde_json::json!({
        "is_available": is_available,
        "balance_infos": [{
            "currency": "USD",
            "total_balance": "0.72",
            "granted_balance": "0.00",
            "topped_up_balance": "0.72"
        }]
    })
}

#[test]
fn deepseek_balance_json_is_parsed() {
    let q = parse_deepseek_balance_json(&deepseek_usd(true));
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].label, "DeepSeek Balance");
    assert_eq!(q[0].remaining_pct, None);
    assert_eq!(q[0].resets_at, None);
    assert!(!q[0].disabled);
    assert_eq!(
        q[0].detail.as_deref(),
        Some("$0.72 USD (topped up: $0.72, granted: $0.00)")
    );
}

#[test]
fn deepseek_balance_json_labels_each_currency() {
    let v = serde_json::json!({
        "is_available": true,
        "balance_infos": [
            {"currency": "CNY", "total_balance": "12.50", "granted_balance": "2.00", "topped_up_balance": "10.50"},
            {"currency": "EUR", "total_balance": "1.00", "granted_balance": "0.00", "topped_up_balance": "1.00"}
        ]
    });
    let q = parse_deepseek_balance_json(&v);
    let labels: Vec<&str> = q.iter().map(|b| b.label.as_str()).collect();
    assert_eq!(labels, ["DeepSeek (CNY)", "DeepSeek (EUR)"]);
    assert_eq!(
        q[0].detail.as_deref(),
        Some("¥12.50 CNY (topped up: ¥10.50, granted: ¥2.00)")
    );
    // Unknown currencies carry no symbol.
    assert_eq!(
        q[1].detail.as_deref(),
        Some("1.00 EUR (topped up: 1.00, granted: 0.00)")
    );
}

#[test]
fn deepseek_balance_json_unavailable_is_disabled() {
    let q = parse_deepseek_balance_json(&deepseek_usd(false));
    assert_eq!(q.len(), 1);
    assert!(q[0].disabled);
    assert!(q[0].detail.is_some());
    assert!(parse_deepseek_balance_json(&serde_json::json!({"is_available": true})).is_empty());
}

#[test]
fn deepseek_row_renders_cleanly() {
    let row = |is_available: bool| AccountUsage {
        name: "opencode/deepseek".to_string(),
        backend: Agy,
        enabled: true,
        tags: BTreeSet::new(),
        last_5h: UsageWindow::default(),
        day: UsageWindow::default(),
        week: UsageWindow::default(),
        cooldown_until: None,
        native: None,
        quotas: parse_deepseek_balance_json(&deepseek_usd(is_available)),
        provider_label: Some("opencode".to_string()),
        priority: DEFAULT_PRIORITY,
        quota_note: None,
    };
    // No `Local` line: the provider row has no local turns.
    let text = format_account_usage_text(&[row(true)], NOW);
    assert_eq!(
        text,
        concat!(
            "opencode/deepseek (opencode) [enabled]\n",
            "  DeepSeek Balance  $0.72 USD (topped up: $0.72, granted: $0.00)\n",
        )
    );
    let text = format_account_usage_text(&[row(false)], NOW);
    assert!(text.ends_with("granted: $0.00) (unavailable)\n"), "{text}");
    assert!(!text.contains("Local"), "{text}");
}

#[test]
fn idle_accounts_need_refresh_only_after_the_window() {
    const IDLE: u64 = 4 * 3600;
    // Never used and never refreshed: idle without bound.
    assert!(account_needs_refresh(None, None, NOW, IDLE));
    // Recent activity keeps the account warm.
    assert!(!account_needs_refresh(Some(NOW - 60), None, NOW, IDLE));
    // Old activity, but a recent refresh counts as activity.
    assert!(!account_needs_refresh(
        Some(NOW - 10 * 3600),
        Some(NOW - 600),
        NOW,
        IDLE
    ));
    // Old on both counts.
    assert!(account_needs_refresh(
        Some(NOW - 10 * 3600),
        Some(NOW - 5 * 3600),
        NOW,
        IDLE
    ));
    // Exactly at the window is not yet idle; one second past it is.
    assert!(!account_needs_refresh(Some(NOW - IDLE), None, NOW, IDLE));
    assert!(account_needs_refresh(Some(NOW - IDLE - 1), None, NOW, IDLE));
    // A future timestamp (clock skew) is not idle.
    assert!(!account_needs_refresh(Some(NOW + 100), None, NOW, IDLE));
    // Refreshed recently but never used.
    assert!(!account_needs_refresh(None, Some(NOW - 60), NOW, IDLE));
}

#[tokio::test]
async fn refresh_skips_disabled_and_missing_stores() {
    let (_dir, store) = temp_store();
    // No accounts directory yet: nothing to refresh, and no error.
    assert_eq!(refresh_idle_accounts(&store, 0).await, 0);
    // A registered but disabled account is never touched.
    store.add("off", Claude, BTreeSet::new()).expect("add");
    assert_eq!(refresh_idle_accounts(&store, 0).await, 0);
}

#[test]
fn pool_keys_differ_by_account() {
    let key = |account: Option<&str>| PoolKey {
        backend: "claude".to_string(),
        model: "m".to_string(),
        reasoning: None,
        cwd: PathBuf::from("/work"),
        permission: "ask".to_string(),
        account: account.map(str::to_string),
        cfg_hash: 7,
    };
    assert_ne!(key(Some("a")), key(Some("b")));
    assert_ne!(key(Some("a")), key(None));
}

#[test]
fn family_health_reports_empty_ready_cooling_and_disabled() {
    let (_dir, store) = temp_store();
    // Empty registry -> Ready (normal default login)
    assert_eq!(family_health(&store, Claude), FamilyHealth::Ready);
    assert_eq!(family_health(&store, Agy), FamilyHealth::Ready);

    // Only disabled accounts -> Disabled
    store.add("off", Claude, BTreeSet::new()).expect("add");
    assert_eq!(family_health(&store, Claude), FamilyHealth::Disabled);
    // Unrelated family still has 0 accounts -> Ready
    assert_eq!(family_health(&store, Agy), FamilyHealth::Ready);

    // At least one enabled, non-cooling account -> Ready
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    assert_eq!(family_health(&store, Claude), FamilyHealth::Ready);

    // One cooling, one still usable -> Ready
    note_failure(&store, "a", "rate limit, retry-after: 600");
    assert_eq!(family_health(&store, Claude), FamilyHealth::Ready);

    // All enabled cooling -> Cooling with earliest reset
    note_failure(&store, "b", "rate limit, retry-after: 3000");
    match family_health(&store, Claude) {
        FamilyHealth::Cooling { reset_in_secs } => {
            assert!(
                reset_in_secs > 0 && reset_in_secs <= 600,
                "expected earliest reset <= 600s, got {reset_in_secs}"
            );
        }
        other => panic!("expected Cooling, got {other:?}"),
    }

    // Disabling all accounts -> Disabled
    store.set_enabled("a", false).expect("disable a");
    store.set_enabled("b", false).expect("disable b");
    assert_eq!(family_health(&store, Claude), FamilyHealth::Disabled);
}

// ---- priority & HighestQuota ----

fn qb(label: &str, pct: Option<f64>) -> QuotaBucket {
    QuotaBucket {
        label: label.to_string(),
        remaining_pct: pct,
        resets_at: None,
        disabled: false,
        detail: None,
    }
}

fn claude_buckets(five: f64, seven: f64) -> Vec<QuotaBucket> {
    vec![qb("5h", Some(five)), qb("7d", Some(seven))]
}

/// Seeds a fresh snapshot whose score is `min(five, seven)`.
fn seed_fresh(store: &AccountStore, name: &str, pct: f64) {
    seed_quota(store, name, now_secs(), claude_buckets(pct, 100.0));
}

fn pick_hq(store: &AccountStore, exclude: &[String]) -> String {
    select(
        store,
        BackendPreset::Claude,
        None,
        None,
        HighestQuota,
        exclude,
    )
    .expect("select")
    .account
    .expect("account")
    .name
}

#[test]
fn old_registry_without_priority_loads_as_default() {
    let (_dir, store) = temp_store();
    store.add("a", Claude, BTreeSet::new()).expect("add");
    let old = r#"{"version":1,"accounts":[{"name":"a","backend":"claude","tags":[],"enabled":true,"created_at":1}]}"#;
    fs::write(store.root().join("registry.json"), old).expect("write");
    assert_eq!(store.get("a").expect("get").expect("a").priority, 100);
    assert_eq!(store.summaries().expect("summaries")[0].priority, 100);
}

#[test]
fn out_of_range_priority_in_registry_is_rejected() {
    let (_dir, store) = temp_store();
    store.add("a", Claude, BTreeSet::new()).expect("add");
    let bad = r#"{"version":1,"accounts":[{"name":"a","backend":"claude","tags":[],"enabled":true,"created_at":1,"priority":10000}]}"#;
    fs::write(store.root().join("registry.json"), bad).expect("write");
    assert!(store.list().is_err());
}

#[test]
fn set_priority_validates_range_and_account() {
    let (_dir, store) = temp_store();
    store.add("a", Claude, BTreeSet::new()).expect("add");
    assert_eq!(store.get("a").unwrap().unwrap().priority, DEFAULT_PRIORITY);
    for bad in [-1, 10_000, i32::MAX, i32::MIN] {
        assert!(validate_priority(bad).is_err(), "{bad}");
        assert!(store.set_priority("a", bad).is_err(), "{bad}");
    }
    assert!(store.set_priority("missing", 5).is_err());
    store.set_priority("a", 0).expect("min");
    assert_eq!(store.get("a").unwrap().unwrap().priority, 0);
    store.set_priority("a", 9999).expect("max");
    assert_eq!(store.summaries().unwrap()[0].priority, 9999);
}

#[test]
fn failover_follows_priority_then_name() {
    let (_dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    assert_eq!(claude_pick(&store, Failover), "a");
    store.set_priority("c", 1).expect("c");
    assert_eq!(claude_pick(&store, Failover), "c");
    // Equal priority falls back to the name.
    store.set_priority("b", 1).expect("b");
    assert_eq!(claude_pick(&store, Failover), "b");
    // A cooling account is skipped even with the best priority.
    note_failure(&store, "b", "rate limit, retry-after: 600");
    assert_eq!(claude_pick(&store, Failover), "c");
}

#[test]
fn quota_score_takes_the_minimum_window() {
    assert_eq!(quota_score(&claude_buckets(90.0, 2.0), None), Some(2.0));
    assert_eq!(quota_score(&claude_buckets(30.0, 80.0), None), Some(30.0));
    assert_eq!(quota_score(&[], None), None);
    // Out-of-range values are clamped.
    assert_eq!(quota_score(&[qb("5h", Some(150.0))], None), Some(100.0));
    assert_eq!(quota_score(&[qb("5h", Some(-5.0))], None), Some(0.0));
    // Buckets without a percentage are ignored.
    assert_eq!(
        quota_score(&[qb("5h", None), qb("7d", Some(40.0))], None),
        Some(40.0)
    );
    assert_eq!(quota_score(&[qb("5h", None)], None), None);
}

#[test]
fn quota_score_includes_model_windows_only_with_a_hint() {
    let buckets = vec![
        qb("5h", Some(80.0)),
        qb("7d", Some(70.0)),
        qb("Sonnet 7d", Some(20.0)),
        qb("Opus 7d", Some(5.0)),
    ];
    assert_eq!(quota_score(&buckets, None), Some(70.0));
    assert_eq!(quota_score(&buckets, Some("claude-sonnet-4")), Some(20.0));
    assert_eq!(quota_score(&buckets, Some("OPUS")), Some(5.0));
    assert_eq!(quota_score(&buckets, Some("haiku")), Some(70.0));
}

#[test]
fn quota_score_disabled_counts_as_zero_and_detail_is_skipped() {
    let mut disabled = qb("5h", None);
    disabled.disabled = true;
    assert_eq!(
        quota_score(&[disabled, qb("7d", Some(60.0))], None),
        Some(0.0)
    );

    let mut balance = qb("DeepSeek Balance", None);
    balance.detail = Some("$1.00 USD".to_string());
    assert_eq!(quota_score(&[balance.clone()], None), None);
    // A detail bucket never contributes, even when labelled like a window.
    balance.label = "5h".to_string();
    assert_eq!(quota_score(&[balance], None), None);
}

#[test]
fn quota_score_selects_agy_group_by_hint() {
    let buckets = vec![
        qb("Gemini 5h", Some(90.0)),
        qb("Gemini 7d", Some(60.0)),
        qb("Claude/GPT 5h", Some(10.0)),
        qb("Claude/GPT 7d", Some(40.0)),
    ];
    assert_eq!(quota_score(&buckets, Some("gemini-3-pro")), Some(60.0));
    assert_eq!(quota_score(&buckets, None), Some(10.0));
    assert_eq!(quota_score(&buckets, Some("claude-sonnet")), Some(10.0));
    // Without a Claude/GPT group the minimum over all groups is used.
    let gemini_only = &buckets[..2];
    assert_eq!(quota_score(gemini_only, None), Some(60.0));
    // A disabled group bucket zeroes its group only.
    let mut off = qb("Claude/GPT 5h", None);
    off.disabled = true;
    assert_eq!(
        quota_score(&[off, qb("Gemini 5h", Some(50.0))], None),
        Some(0.0)
    );
    assert_eq!(
        quota_score(
            &[qb("Claude/GPT 5h", Some(50.0)), qb("Gemini 5h", Some(5.0))],
            Some("gemini")
        ),
        Some(5.0)
    );
}

#[test]
fn highest_quota_orders_by_tier_then_score() {
    let (_dir, store) = temp_store();
    for name in ["a", "b", "c", "d"] {
        enabled(&store, name, Claude);
    }
    seed_fresh(&store, "a", 5.0); // tier 2
    seed_fresh(&store, "b", 50.0); // tier 0
    seed_fresh(&store, "c", 90.0); // tier 0, best
    // d: no snapshot -> tier 1
    assert_eq!(pick_hq(&store, &[]), "c");
    assert_eq!(pick_hq(&store, &["c".to_string()]), "b");
    // Unknown beats a nearly exhausted account.
    assert_eq!(pick_hq(&store, &["c".to_string(), "b".to_string()]), "d");
    // A nearly exhausted account is still used when it is the only one left.
    let rest = ["b", "c", "d"].map(String::from);
    assert_eq!(pick_hq(&store, &rest), "a");
}

#[test]
fn highest_quota_without_data_falls_back_to_priority() {
    let (_dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    assert_eq!(pick_hq(&store, &[]), "a");
    store.set_priority("c", 1).expect("c");
    assert_eq!(pick_hq(&store, &[]), "c");
    // Load breaks the tie before priority.
    let held = select(&store, BackendPreset::Claude, None, None, HighestQuota, &[]).expect("hold");
    assert_eq!(held.account.as_ref().map(|a| a.name.as_str()), Some("c"));
    assert_eq!(pick_hq(&store, &[]), "a");
    drop(held);
    assert_eq!(pick_hq(&store, &[]), "c");
}

#[test]
fn highest_quota_quantizes_to_five_point_buckets() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    store.set_priority("a", 1).expect("a");
    // 71 and 72 share a bucket, so priority decides.
    seed_fresh(&store, "a", 71.0);
    seed_fresh(&store, "b", 72.0);
    assert_eq!(pick_hq(&store, &[]), "a");
    // A full bucket higher wins.
    seed_fresh(&store, "b", 80.0);
    assert_eq!(pick_hq(&store, &[]), "b");
}

#[test]
fn highest_quota_keeps_sticky_sessions_and_skips_cooldown() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    seed_fresh(&store, "a", 5.0);
    seed_fresh(&store, "b", 95.0);
    bind_session(&store, "sess", "a").expect("bind");
    let resumed = select(
        &store,
        BackendPreset::Claude,
        None,
        Some("sess"),
        HighestQuota,
        &[],
    )
    .expect("resume");
    assert_eq!(resumed.account.map(|a| a.name), Some("a".to_string()));
    // A new session picks the better account, and a cooling one is never a candidate.
    assert_eq!(pick_hq(&store, &[]), "b");
    note_failure(&store, "b", "rate limit, retry-after: 600");
    assert_eq!(pick_hq(&store, &[]), "a");
}

#[test]
fn highest_quota_ignores_stale_snapshots() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    seed_fresh(&store, "a", 40.0);
    // More than 30 minutes old: unknown, so tier 1 behind the known account.
    seed_quota(&store, "b", now_secs() - 1801, claude_buckets(99.0, 99.0));
    assert_eq!(pick_hq(&store, &[]), "a");
    // Both stale: back to priority order.
    seed_quota(&store, "a", now_secs() - 3600, claude_buckets(99.0, 99.0));
    store.set_priority("b", 1).expect("b");
    assert_eq!(pick_hq(&store, &[]), "b");
}

#[test]
fn empty_fetch_keeps_the_good_snapshot() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    seed_quota(&store, "a", 1_000, claude_buckets(60.0, 70.0));
    store_quota_snapshot(&store, &[("a".to_string(), Vec::new())], 2_000).expect("empty");
    let snap = load_quota_snapshots(&store).remove("a").expect("snapshot");
    assert_eq!(snap.fetched_at, 1_000);
    assert_eq!(snap.buckets, claude_buckets(60.0, 70.0));
    // A real result replaces it.
    store_quota_snapshot(
        &store,
        &[("a".to_string(), claude_buckets(10.0, 20.0))],
        3_000,
    )
    .expect("fresh");
    let snap = load_quota_snapshots(&store).remove("a").expect("snapshot");
    assert_eq!(snap.fetched_at, 3_000);
    assert_eq!(snap.buckets, claude_buckets(10.0, 20.0));
}

#[test]
fn quota_snapshot_percentages_are_reclamped_on_read() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    seed_quota(&store, "a", now_secs(), vec![qb("5h", Some(500.0))]);
    let snap = load_quota_snapshots(&store).remove("a").expect("snapshot");
    assert_eq!(snap.buckets[0].remaining_pct, Some(100.0));
}

#[test]
fn removing_an_account_drops_its_snapshot() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    seed_fresh(&store, "a", 50.0);
    seed_fresh(&store, "b", 50.0);
    store.remove("a").expect("remove");
    let snaps = load_quota_snapshots(&store);
    assert!(!snaps.contains_key("a"));
    assert!(snaps.contains_key("b"));
}

#[tokio::test]
async fn refresh_quota_cache_is_a_noop_in_tests() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    refresh_quota_cache(&store, Claude, std::time::Duration::from_secs(0)).await;
    assert!(!store.root().join("quota.json").exists());
}

#[cfg(unix)]
#[test]
fn quota_file_is_private_secret_free_and_masked() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, store) = temp_store();
    let account = enabled(&store, "work", Claude);
    store_quota_snapshot(
        &store,
        &[("work".to_string(), claude_buckets(50.0, 60.0))],
        1,
    )
    .expect("store");
    let path = store.root().join("quota.json");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let text = fs::read_to_string(&path)
        .expect("read")
        .to_ascii_lowercase();
    assert!(!text.contains("token"), "{text}");
    // The whole accounts root, quota.json included, is hidden behind a tmpfs in the sandbox.
    let root = store.root().to_str().expect("utf8").to_string();
    let plan = build_plan(
        &store,
        Some(&account),
        Some(&dir.path().join("home")),
        "claude".to_string(),
        Vec::new(),
        true,
    )
    .expect("plan");
    assert!(path.starts_with(&root));
    assert!(
        plan.args
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == root)
    );
}
