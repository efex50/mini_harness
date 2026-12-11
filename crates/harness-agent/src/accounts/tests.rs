use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use harness_core::error::{FetchFailure, FetchOutcome};
use tempfile::TempDir;

use super::AccountBackend::{Agy, Claude};
use super::isolation::build_plan;
use super::router::AccountStrategy::{CacheRobin, Failover, HighestQuota, LeastLoaded, RoundRobin};
use super::router::{
    AffinityHint, CacheRobinTuning, FamilyHealth, affinity_key, affinity_live_count, bind_session,
    current_parent_account, family_health, fnv1a64, model_class, select, select_at,
    select_with_hint, select_with_tuning, with_parent_account,
};
use super::usage::{
    AccountUsage, QuotaBucket, QuotaSnapshot, UsageWindow, account_needs_refresh,
    claude_usage_outcome, exhausted_accounts, format_account_usage_text, format_quota_bar,
    format_reset_in, is_quota_error, load_quota_snapshots, note_failure, parse_agy_usage_tsv,
    parse_claude_oauth_usage_json, parse_deepseek_balance_json, parse_reset_time, quota_score,
    quota_view, record_at, refresh_idle_accounts, refresh_quota_cache, seed_quota,
    store_quota_snapshot, usage_report, windows_at, with_cached_fallback,
};
use super::{
    Account, AccountBackend, AccountStore, DEFAULT_PRIORITY, InBandQuotaError, QUOTA_EXIT_CODE,
    bound_account, in_band_quota_warning_text, now_secs, validate_name, validate_priority,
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
    // BUG-006: an unpinned resume leaves a cooling account when a usable one exists (the ACP
    // layer replays the history onto it); the binding itself is kept.
    assert_eq!(resumed.account.map(|a| a.name), Some("a".to_string()));
    assert_eq!(bound_account(&store, "s1").as_deref(), Some("b"));
    // Without a usable alternative the bound account is kept.
    note_failure(&store, "a", "rate limit, retry-after: 600");
    let stuck = select(
        &store,
        BackendPreset::Claude,
        None,
        Some("s1"),
        Failover,
        &[],
    )
    .expect("resume without alternative");
    assert_eq!(stuck.account.map(|a| a.name), Some("b".to_string()));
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
        "⚠ Third-party quota reached for claude-opus-4-6",
        "Quota Reached",
        "third-party quota",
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

// ---- CacheRobin ----

fn hint_for(cwd: &std::path::Path, model: Option<&str>, parent: Option<&str>) -> AffinityHint {
    AffinityHint {
        cwd: Some(cwd.to_path_buf()),
        model: model.map(str::to_string),
        parent_account: parent.map(str::to_string),
    }
}

fn pick_cr_at(
    store: &AccountStore,
    backend: BackendPreset,
    hint: Option<&AffinityHint>,
    now: u64,
    tuning: CacheRobinTuning,
    exclude: &[String],
) -> super::router::Selection {
    select_at(
        store, backend, None, None, CacheRobin, exclude, hint, now, tuning,
    )
    .expect("cache_robin select")
}

#[test]
fn cache_robin_fnv1a_model_class_and_key_helpers() {
    assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);

    assert_eq!(model_class(None), "default");
    assert_eq!(model_class(Some("  ")), "default");
    assert_eq!(model_class(Some("default")), "default");
    assert_eq!(model_class(Some("claude-opus-4-6")), "opus");
    assert_eq!(model_class(Some("OPUS")), "opus");
    assert_eq!(model_class(Some("claude-sonnet-4-6")), "sonnet");
    assert_eq!(model_class(Some("claude-haiku-4-5-20251001")), "haiku");
    assert_eq!(model_class(Some("gemini-4-neon")), "neon");
    assert_eq!(model_class(Some("gemini-4-hydrogen")), "hydrogen");
    assert_eq!(model_class(Some("gemini-3.8-flash")), "flash");

    let dir = tempfile::tempdir().expect("tempdir");
    let proj = dir.path().join("proj");
    fs::create_dir_all(&proj).expect("mkdir");
    let h1 = hint_for(&proj, Some("claude-sonnet-4-6"), None);
    let h2 = hint_for(&proj.join("."), Some("sonnet"), None);
    assert_eq!(
        affinity_key(Claude, Some(&h1)),
        affinity_key(Claude, Some(&h2))
    );
    assert!(affinity_key(Claude, Some(&h1)).starts_with("claude:sonnet:"));
}

#[test]
fn cache_robin_warm_stickiness_within_ttl_and_active_lease() {
    let (dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    let proj = dir.path().join("proj-a");
    let stale_proj = dir.path().join("proj-stale");
    let h = hint_for(&proj, Some("sonnet"), None);
    let h_stale = hint_for(&stale_proj, Some("sonnet"), None);
    let key = affinity_key(Claude, Some(&h));
    let stale_key = affinity_key(Claude, Some(&h_stale));
    let tuning = CacheRobinTuning::default();

    let t0 = NOW;
    let first = pick_cr_at(&store, BackendPreset::Claude, Some(&h), t0, tuning, &[]);
    let bound = first.account.as_ref().expect("account").name.clone();
    assert_eq!(bound, "a");
    drop(first);

    // Warm hit within TTL (t0 + 250 <= t0 + 300) slides window to t0 + 250.
    let second = pick_cr_at(
        &store,
        BackendPreset::Claude,
        Some(&h),
        t0 + 250,
        tuning,
        &[],
    );
    assert_eq!(second.account.as_ref().unwrap().name, bound);
    drop(second);

    // Still sticky at t0 + 500 because sliding window moved to t0 + 250 (diff 250 <= 300).
    let third = pick_cr_at(
        &store,
        BackendPreset::Claude,
        Some(&h),
        t0 + 500,
        tuning,
        &[],
    );
    assert_eq!(third.account.as_ref().unwrap().name, bound);
    // Keep `third` alive! While active lease is held, `key` must survive past TTL (t0 + 1000).
    assert_eq!(affinity_live_count(&store, &key), 1);

    // Add a separate stale key without live leases, then trigger at t0 + 1000.
    let s_cold = pick_cr_at(
        &store,
        BackendPreset::Claude,
        Some(&h_stale),
        t0 + 500,
        tuning,
        &[],
    );
    drop(s_cold);
    assert_eq!(affinity_live_count(&store, &stale_key), 0);

    // At t0 + 1000: `key` has live lease (`third`), so it remains sticky; `stale_key` is expired
    // with no live leases, so GC prunes it on the write.
    let still_warm = pick_cr_at(
        &store,
        BackendPreset::Claude,
        Some(&h),
        t0 + 1000,
        tuning,
        &[],
    );
    assert_eq!(still_warm.account.as_ref().unwrap().name, bound);
    drop(still_warm);
    drop(third);
    assert_eq!(affinity_live_count(&store, &key), 0);

    let state: super::State = store.load(super::STATE_FILE).expect("load state");
    assert!(state.affinity.contains_key(&key));
    assert!(!state.affinity.contains_key(&stale_key));

    // Once all leases are dropped and TTL elapses (t0 + 1400 > t0 + 1000 + 300), `key` expires
    // and rotates fairly to the next RR account.
    let after_ttl = pick_cr_at(
        &store,
        BackendPreset::Claude,
        Some(&h),
        t0 + 1400,
        tuning,
        &[],
    );
    assert_ne!(after_ttl.account.as_ref().unwrap().name, bound);
}

#[test]
fn cache_robin_fair_round_robin_across_cold_keys_and_skips_low_quota() {
    let (dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    // `b` is below 10%, so cold allocations skip `b` when `a` and `c` are healthy/unknown.
    seed_fresh(&store, "a", 85.0);
    seed_fresh(&store, "b", 5.0);
    seed_fresh(&store, "c", 70.0);

    let tuning = CacheRobinTuning::default();
    let picks: Vec<String> = ["p1", "p2", "p3", "p4"]
        .into_iter()
        .map(|name| {
            let h = hint_for(&dir.path().join(name), Some("opus"), None);
            pick_cr_at(
                &store,
                BackendPreset::Claude,
                Some(&h),
                now_secs(),
                tuning,
                &[],
            )
            .account
            .unwrap()
            .name
        })
        .collect();
    assert_eq!(picks, ["a", "c", "a", "c"]);

    // Distinct model classes on the same cwd also create distinct cold affinity keys.
    let same_cwd = dir.path().join("shared");
    let h_sonnet = hint_for(&same_cwd, Some("sonnet"), None);
    let h_haiku = hint_for(&same_cwd, Some("haiku"), None);
    let s1 = pick_cr_at(
        &store,
        BackendPreset::Claude,
        Some(&h_sonnet),
        now_secs(),
        tuning,
        &[],
    )
    .account
    .unwrap()
    .name;
    let s2 = pick_cr_at(
        &store,
        BackendPreset::Claude,
        Some(&h_haiku),
        now_secs(),
        tuning,
        &[],
    )
    .account
    .unwrap()
    .name;
    assert_ne!(s1, s2);
}

#[test]
fn cache_robin_rendezvous_spillover_preserves_affinity() {
    let (dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    let h = hint_for(&dir.path().join("busy-proj"), Some("sonnet"), None);
    let key = affinity_key(Claude, Some(&h));
    let tuning = CacheRobinTuning::default(); // min_cap = 4, overload_factor = 1.25

    // First 4 concurrent leases hit the primary bound account `a`.
    let mut primary_leases = Vec::new();
    for _ in 0..4 {
        let sel = select_with_tuning(
            &store,
            BackendPreset::Claude,
            None,
            None,
            CacheRobin,
            &[],
            Some(&h),
            tuning,
        )
        .expect("primary lease");
        assert_eq!(sel.account.as_ref().unwrap().name, "a");
        primary_leases.push(sel);
    }

    // Load on `a` is 4 >= cap (4); next 3 overflow leases must deterministically pick the SAME
    // Rendezvous secondary (`!= a`) while keeping `state.affinity[key].account == "a"`.
    let mut overflow_leases = Vec::new();
    for _ in 0..3 {
        let sel = select_with_tuning(
            &store,
            BackendPreset::Claude,
            None,
            None,
            CacheRobin,
            &[],
            Some(&h),
            tuning,
        )
        .expect("spillover lease");
        let name = sel.account.as_ref().unwrap().name.clone();
        assert_ne!(name, "a");
        overflow_leases.push((name, sel));
    }
    let secondary = overflow_leases[0].0.clone();
    assert!(overflow_leases.iter().all(|(n, _)| *n == secondary));

    let state: super::State = store.load(super::STATE_FILE).expect("state");
    assert_eq!(state.affinity.get(&key).unwrap().account, "a");

    // Once primary leases finish, traffic returns immediately to warm primary `a`.
    drop(primary_leases);
    drop(overflow_leases);
    let recovered = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h),
    )
    .expect("recovered");
    assert_eq!(recovered.account.unwrap().name, "a");
}

#[test]
fn cache_robin_permanent_migration_on_cooldown_and_low_quota() {
    let (dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    let h = hint_for(&dir.path().join("proj-migrate"), Some("opus"), None);
    let key = affinity_key(Claude, Some(&h));

    let first = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h),
    )
    .expect("first")
    .account
    .unwrap()
    .name;
    assert_eq!(first, "a");

    // 429 / cooldown permanently migrates `state.affinity[key]` to a healthy replacement.
    note_failure(&store, "a", "HTTP 429 Too Many Requests, retry-after: 600");
    let after_429 = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h),
    )
    .expect("after 429")
    .account
    .unwrap()
    .name;
    assert_ne!(after_429, "a");
    let state: super::State = store.load(super::STATE_FILE).expect("state");
    assert_eq!(state.affinity.get(&key).unwrap().account, after_429);

    // Fresh low quota (< 10%) on current primary while another eligible account is >= 10% (or
    // unknown) permanently migrates `state.affinity[key]`.
    seed_fresh(&store, &after_429, 4.0);
    let third = ["b", "c"]
        .into_iter()
        .find(|n| *n != after_429)
        .expect("other");
    seed_fresh(&store, third, 80.0);

    let after_low_quota = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h),
    )
    .expect("after low quota")
    .account
    .unwrap()
    .name;
    assert_eq!(after_low_quota, third);
    let state: super::State = store.load(super::STATE_FILE).expect("state");
    assert_eq!(state.affinity.get(&key).unwrap().account, third);

    // If ALL remaining eligible accounts drop < 10%, keep binding on `third` (do not thrash).
    seed_fresh(&store, third, 2.0);
    let stay = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h),
    )
    .expect("stay when all low")
    .account
    .unwrap()
    .name;
    assert_eq!(stay, third);
}

#[test]
fn cache_robin_thundering_herd_concurrent_cold_leases() {
    let (dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    let h = hint_for(&dir.path().join("herd"), Some("sonnet"), None);
    let key = affinity_key(Claude, Some(&h));
    let n_threads = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(n_threads));

    let mut handles = Vec::new();
    for _ in 0..n_threads {
        let store = store.clone();
        let h = h.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            select_with_hint(
                &store,
                BackendPreset::Claude,
                None,
                None,
                CacheRobin,
                &[],
                Some(&h),
            )
            .expect("concurrent select")
        }));
    }

    let selections: Vec<_> = handles
        .into_iter()
        .map(|jh| jh.join().expect("thread join"))
        .collect();
    assert_eq!(affinity_live_count(&store, &key), n_threads);

    let state: super::State = store.load(super::STATE_FILE).expect("state");
    let primary = state.affinity.get(&key).expect("bound").account.clone();
    // Cold allocation happened only once despite 8 racing threads.
    assert_eq!(state.round_robin.get("claude").copied(), Some(1));

    let names: Vec<String> = selections
        .iter()
        .map(|s| s.account.as_ref().unwrap().name.clone())
        .collect();
    let primary_count = names.iter().filter(|n| **n == primary).count();
    let overflow: Vec<&String> = names.iter().filter(|n| **n != primary).collect();
    assert_eq!(primary_count, 4);
    assert_eq!(overflow.len(), 4);
    assert!(overflow.iter().all(|n| *n == overflow[0]));

    drop(selections);
    assert_eq!(affinity_live_count(&store, &key), 0);
}

#[test]
fn cache_robin_single_account_stays_bound_under_overload() {
    let (dir, store) = temp_store();
    enabled(&store, "solo", Claude);
    let h = hint_for(&dir.path().join("solo-proj"), Some("haiku"), None);

    let mut held = Vec::new();
    for _ in 0..6 {
        let sel = select_with_hint(
            &store,
            BackendPreset::Claude,
            None,
            None,
            CacheRobin,
            &[],
            Some(&h),
        )
        .expect("single account select");
        assert_eq!(sel.account.as_ref().unwrap().name, "solo");
        held.push(sel);
    }
}

#[test]
fn cache_robin_legacy_state_compat_and_sticky_robin_alias() {
    let (dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    let legacy = r#"{"sessions":[["s1","a"]],"round_robin":{"claude":1},"cooldowns":{}}"#;
    let state_path = store.root().join(super::STATE_FILE);
    fs::write(&state_path, legacy).expect("write legacy state");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_path, fs::Permissions::from_mode(0o600)).expect("chmod");
    }

    let h = hint_for(&dir.path().join("legacy-proj"), Some("sonnet"), None);
    let picked = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h),
    )
    .expect("select on legacy state");
    assert_eq!(picked.account.unwrap().name, "b");

    let loaded: super::State = store.load(super::STATE_FILE).expect("reload");
    assert_eq!(loaded.sessions, vec![("s1".to_string(), "a".to_string())]);
    assert_eq!(loaded.affinity.len(), 1);

    let parsed: super::AccountStrategy = serde_json::from_str(r#""sticky_robin""#).expect("alias");
    assert_eq!(parsed, CacheRobin);
    assert_eq!(
        "sticky_robin"
            .parse::<super::AccountStrategy>()
            .expect("FromStr"),
        CacheRobin
    );
    assert_eq!(
        serde_json::to_string(&CacheRobin).expect("serialize"),
        r#""cache_robin""#
    );
    assert_eq!(CacheRobin.to_string(), "cache_robin");
}

#[tokio::test]
async fn cache_robin_parent_account_inheritance() {
    let (dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    enabled(&store, "g1", Agy);
    let proj = dir.path().join("parent-proj");

    // Pre-bind `proj` to `a`, then ask with `parent_account = Some("b")` -> `b` wins directly.
    let h_plain = hint_for(&proj, Some("sonnet"), None);
    let first = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h_plain),
    )
    .expect("bind");
    assert_eq!(first.account.unwrap().name, "a");

    let h_child = hint_for(&proj, Some("sonnet"), Some("b"));
    let child = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h_child),
    )
    .expect("inherit");
    assert_eq!(child.account.unwrap().name, "b");

    // Cross-family parent account (`g1` is Agy) is ignored for Claude and falls back to `a`.
    let h_cross = hint_for(&proj, Some("sonnet"), Some("g1"));
    let cross = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h_cross),
    )
    .expect("cross family");
    assert_eq!(cross.account.unwrap().name, "a");

    // Cooling or excluded parent account is ignored and falls back to normal CacheRobin (`a`).
    let excluded = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &["b".to_string()],
        Some(&h_child),
    )
    .expect("excluded parent");
    assert_eq!(excluded.account.unwrap().name, "a");

    note_failure(&store, "b", "rate limit, retry-after: 600");
    let cooled = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h_child),
    )
    .expect("cooled parent");
    assert_eq!(cooled.account.unwrap().name, "a");

    // Verify async task-local propagation helper.
    let scoped =
        with_parent_account(Some("b".to_string()), async { current_parent_account() }).await;
    assert_eq!(scoped.as_deref(), Some("b"));
}

// ---- BUG-006: in-band quota warnings, exhausted snapshots, resume rebinding ----

const INDIVIDUAL_QUOTA: &str = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h9m7s.";

/// Three agy accounts: `murat-agy` and `mustafa-gemini` at priority 100, `efe-gemini` at 200.
fn agy_trio(store: &AccountStore) {
    enabled(store, "murat-agy", Agy);
    enabled(store, "mustafa-gemini", Agy);
    enabled(store, "efe-gemini", Agy);
    store
        .set_priority("murat-agy", 100)
        .expect("murat priority");
    store
        .set_priority("mustafa-gemini", 100)
        .expect("mustafa priority");
    store.set_priority("efe-gemini", 200).expect("efe priority");
}

fn agy_pick(store: &AccountStore, strategy: super::router::AccountStrategy) -> String {
    select(store, BackendPreset::Agy, None, None, strategy, &[])
        .expect("select")
        .account
        .expect("account")
        .name
}

#[test]
fn parse_reset_time_understands_agy_resets_in() {
    let cases = [
        (INDIVIDUAL_QUOTA, Some(NOW + 2 * 3600 + 9 * 60 + 7)),
        ("resets in 45m", Some(NOW + 45 * 60)),
        ("Resets in 1h 30m", Some(NOW + 5400)),
        ("try again in 2h9m7s", Some(NOW + 7747)),
        ("Quota resets in 2 hours and 3 minutes", Some(NOW + 7380)),
        ("resets in 1d", Some(NOW + DAY)),
    ];
    for (text, expected) in cases {
        assert_eq!(parse_reset_time(text, NOW), expected, "{text}");
    }
}

#[test]
fn individual_quota_reached_is_a_quota_error() {
    assert!(is_quota_error(INDIVIDUAL_QUOTA));
    assert!(is_quota_error("Individual quota reached"));
}

#[test]
fn in_band_quota_warning_text_cases() {
    assert_eq!(
        in_band_quota_warning_text(INDIVIDUAL_QUOTA),
        Some(INDIVIDUAL_QUOTA)
    );
    // Warning on its own line after prose: only the warning line is returned.
    let answer = format!("I'll inspect the files first.\n\n{INDIVIDUAL_QUOTA}\n");
    assert_eq!(in_band_quota_warning_text(&answer), Some(INDIVIDUAL_QUOTA));
    // A warning-shaped line that is not a quota error.
    assert_eq!(
        in_band_quota_warning_text("⚠ Warning: unused variable x"),
        None
    );
    // A marker mid-line does not start a warning.
    assert_eq!(
        in_band_quota_warning_text("see the ⚠ quota reached note"),
        None
    );
    // Over IN_BAND_WARNING_MAX_BYTES (512) is rejected.
    let long = format!("⚠ quota reached {}", "x".repeat(600));
    assert_eq!(in_band_quota_warning_text(&long), None);
}

#[test]
fn in_band_quota_error_display_is_a_quota_error() {
    let with_account = InBandQuotaError {
        account: Some("murat-agy".to_string()),
        warning: INDIVIDUAL_QUOTA.to_string(),
    };
    let text = with_account.to_string();
    assert!(text.contains(INDIVIDUAL_QUOTA), "{text}");
    assert!(is_quota_error(&text), "{text}");

    let without_account = InBandQuotaError {
        account: None,
        warning: INDIVIDUAL_QUOTA.to_string(),
    };
    let text = without_account.to_string();
    assert!(is_quota_error(&text), "{text}");
    let _: &dyn std::error::Error = &without_account;

    assert_eq!(QUOTA_EXIT_CODE, 75);
}

#[test]
fn in_band_cooldown_persists_and_failover_skips_it_in_a_fresh_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("accounts");
    let store = AccountStore::open(root.clone());
    agy_trio(&store);
    assert_eq!(agy_pick(&store, Failover), "murat-agy");

    note_failure(&store, "murat-agy", INDIVIDUAL_QUOTA);
    // A new store over the same root simulates a fresh process.
    let fresh = AccountStore::open(root);
    assert_eq!(agy_pick(&fresh, Failover), "mustafa-gemini");

    let now = now_secs();
    let until = fresh
        .summaries()
        .expect("summaries")
        .into_iter()
        .find(|s| s.name == "murat-agy")
        .and_then(|s| s.cooldown_until)
        .expect("cooldown");
    assert!(
        until >= now + 7747 - 5 && until <= now + 7747 + 5,
        "cooldown_until {until} is not ~7747s after now {now}"
    );
}

#[test]
fn failover_skips_exhausted_quota_snapshot() {
    let (_dir, store) = temp_store();
    agy_trio(&store);
    let now = now_secs();
    let exhausted_gemini = || vec![qb("Gemini 5h", Some(0.0)), qb("Claude/GPT 5h", Some(100.0))];
    store_quota_snapshot(
        &store,
        &[("murat-agy".to_string(), exhausted_gemini())],
        now,
    )
    .expect("snapshot");

    let hinted = AffinityHint {
        cwd: None,
        model: Some("gemini-4-hydrogen".to_string()),
        parent_account: None,
    };
    let with_hint = select_with_hint(
        &store,
        BackendPreset::Agy,
        None,
        None,
        Failover,
        &[],
        Some(&hinted),
    )
    .expect("hinted select")
    .account
    .expect("account")
    .name;
    assert_eq!(with_hint, "mustafa-gemini");
    assert_eq!(agy_pick(&store, Failover), "mustafa-gemini");
    assert!(exhausted_accounts(&store, now, None).contains("murat-agy"));

    // Every account exhausted: selection still succeeds, in priority then name order.
    store_quota_snapshot(
        &store,
        &[
            ("mustafa-gemini".to_string(), exhausted_gemini()),
            ("efe-gemini".to_string(), exhausted_gemini()),
        ],
        now,
    )
    .expect("snapshot");
    assert_eq!(exhausted_accounts(&store, now, None).len(), 3);
    assert_eq!(agy_pick(&store, Failover), "murat-agy");
}

#[test]
fn resume_rebinds_off_a_cooling_account() {
    let (_dir, store) = temp_store();
    agy_trio(&store);
    bind_session(&store, "s1", "murat-agy").expect("bind");
    note_failure(&store, "murat-agy", INDIVIDUAL_QUOTA);

    let resumed = select(&store, BackendPreset::Agy, None, Some("s1"), Failover, &[])
        .expect("resume")
        .account
        .expect("account")
        .name;
    assert_eq!(resumed, "mustafa-gemini");
    // The binding itself is kept; only this launch went elsewhere.
    assert_eq!(bound_account(&store, "s1").as_deref(), Some("murat-agy"));

    // A pinned account still behaves as before.
    let pinned = select(
        &store,
        BackendPreset::Agy,
        Some("murat-agy"),
        Some("s1"),
        Failover,
        &[],
    )
    .expect("pinned resume")
    .account
    .expect("account")
    .name;
    assert_eq!(pinned, "murat-agy");

    // With no usable alternative, resume falls back to the bound account.
    note_failure(&store, "mustafa-gemini", INDIVIDUAL_QUOTA);
    note_failure(&store, "efe-gemini", INDIVIDUAL_QUOTA);
    let stuck = select(&store, BackendPreset::Agy, None, Some("s1"), Failover, &[])
        .expect("resume without alternative")
        .account
        .expect("account")
        .name;
    assert_eq!(stuck, "murat-agy");
}

#[test]
fn highest_quota_and_cache_robin_never_pick_a_cooling_account() {
    let (_dir, store) = temp_store();
    agy_trio(&store);
    let now = now_secs();
    store_quota_snapshot(
        &store,
        &[
            ("murat-agy".to_string(), vec![qb("Gemini 5h", Some(100.0))]),
            (
                "mustafa-gemini".to_string(),
                vec![qb("Gemini 5h", Some(40.0))],
            ),
        ],
        now,
    )
    .expect("snapshot");
    assert_eq!(agy_pick(&store, HighestQuota), "murat-agy");

    note_failure(&store, "murat-agy", INDIVIDUAL_QUOTA);
    for strategy in [HighestQuota, CacheRobin] {
        for _ in 0..5 {
            assert_ne!(
                agy_pick(&store, strategy),
                "murat-agy",
                "{}",
                strategy.as_str()
            );
        }
    }
}
