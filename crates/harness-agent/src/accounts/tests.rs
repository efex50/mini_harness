use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use harness_core::error::{FetchFailure, FetchOutcome};
use tempfile::TempDir;

use super::AccountBackend::{Agy, Chatgpt, Claude};
use super::isolation::{NAMED_ENV_REMOVE, build_plan, chatgpt_status};
use super::launch::should_refresh_quota_cache;
use super::router::AccountStrategy::{CacheRobin, Failover, HighestQuota, LeastLoaded, RoundRobin};
use super::router::{
    AffinityHint, CacheRobinTuning, FamilyHealth, ParentAccountPolicy, affinity_key,
    affinity_live_count, bind_session, current_parent_account, current_parent_account_policy,
    family_health, fnv1a64, in_flight_count, model_class, parent_account_is_comfortable, select,
    select_at, select_at_with_policy, select_with_hint, select_with_policy, select_with_tuning,
    with_parent_account, with_parent_account_policy,
};
use super::usage::{
    AccountHealth, AccountUsage, QUOTA_MAX_AGE_SECS, QuotaBucket, QuotaSnapshot, QuotaWindows,
    UsageWindow, account_needs_refresh, classify_check, claude_usage_outcome, exhausted_accounts,
    format_account_usage_text, format_agy_unavailable_native, format_quota_bar, format_reset_in,
    fresh_quota_windows_for_model, is_quota_error, load_quota_snapshots, note_failure,
    note_failure_capped, parse_agy_usage_json, parse_agy_usage_tsv, parse_claude_oauth_usage_json,
    parse_deepseek_balance_json, parse_reset_time, probe_account_health, quota_score, quota_view,
    quota_windows, record_at, refresh_idle_accounts, refresh_quota_cache, seed_quota,
    store_quota_snapshot, usage_report, windows_at, with_cached_fallback,
};
use super::weight::{
    CacheRobinSettings, QUOTA_FACTOR_FLOOR, account_weight, evaluate_account_candidate_in_store,
    explain_cache_robin, format_cache_robin_weights, is_reserve, priority_factor, quota_factor,
    urgency_boost, weighted_cap, weighted_rendezvous_score,
};
use super::{
    Account, AccountBackend, AccountStore, DEFAULT_PRIORITY, InBandQuotaError, QUOTA_EXIT_CODE,
    bound_account, in_band_quota_warning_text, now_secs, plan_account_launch,
    plan_account_launch_with_store, validate_name, validate_pinned_account, validate_priority,
};
use crate::acp::TokenUsage;
use crate::config::BackendPreset;
use crate::settings::AccountIsolationMode;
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
        AccountIsolationMode::Strict,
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

    assert!(
        build_plan(
            &store,
            Some(&account),
            Some(&user_home),
            "claude".to_string(),
            vec!["x".to_string()],
            false,
            AccountIsolationMode::Strict,
        )
        .is_err()
    );

    let plain = build_plan(
        &store,
        Some(&account),
        Some(&user_home),
        "claude".to_string(),
        vec!["x".to_string()],
        false,
        AccountIsolationMode::Dotfiles,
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
        AccountIsolationMode::Strict,
    );
    assert!(no_bwrap.is_err());

    let plan = build_plan(
        &store,
        Some(&account),
        Some(&user_home),
        "agy".to_string(),
        Vec::new(),
        true,
        AccountIsolationMode::Strict,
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

    let dotfiles = build_plan(
        &store,
        Some(&account),
        Some(&user_home),
        "agy".to_string(),
        Vec::new(),
        true,
        AccountIsolationMode::Dotfiles,
    )
    .expect("dotfiles agy");
    assert_eq!(dotfiles.program, "bwrap");
    assert_eq!(
        dotfiles.args,
        vec![
            "--die-with-parent",
            "--unshare-pid",
            "--bind",
            "/",
            "/",
            "--dev-bind",
            "/dev",
            "/dev",
            "--proc",
            "/proc",
            "--bind",
            home.as_str(),
            gemini.as_str(),
            "--",
            "agy",
        ]
    );
    assert!(!dotfiles.args.iter().any(|a| a == "--tmpfs"));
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
        AccountIsolationMode::Strict,
    )
    .expect("plan");
    assert_eq!(plan.program, "claude");
    assert_eq!(plan.args, ["x"]);
    assert!(plan.env_set.is_empty() && plan.env_remove.is_empty());

    enabled(&store, "a", Claude);
    let wrapped = build_plan(
        &store,
        None,
        None,
        "claude".to_string(),
        Vec::new(),
        true,
        AccountIsolationMode::Strict,
    )
    .expect("plan");
    assert_eq!(wrapped.program, "bwrap");
    assert_eq!(wrapped.label_program, "claude");

    let dotfiles_host = build_plan(
        &store,
        None,
        None,
        "claude".to_string(),
        vec!["x".to_string()],
        false,
        AccountIsolationMode::Dotfiles,
    )
    .expect("dotfiles host");
    assert_eq!(dotfiles_host.program, "claude");
    assert_eq!(dotfiles_host.args, ["x"]);
    assert!(dotfiles_host.env_set.is_empty() && dotfiles_host.env_remove.is_empty());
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
fn agy_json_keeps_model_groups_and_orders_windows() {
    let raw = r#"{
        "status": "SUCCESS",
        "response": "Gemini Models\tWeekly Limit Remaining\t100%\t2026-12-19T21:54:19Z\nGemini Models\tFive Hour Limit Remaining\t100%\t2026-12-13T18:53:52Z\nClaude and GPT models\tWeekly Limit Remaining\t100%\t\nClaude and GPT models\tFive Hour Limit Remaining\t100%\t\n",
        "command": {"name": "usage", "data": {"groups": [
            {"name": "Gemini Models", "buckets": [
                {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly",
                 "remaining_fraction":1,"reset_time":"2026-12-19T21:54:19Z"},
                {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h",
                 "remaining_fraction":1,"reset_time":"2026-12-13T18:53:52Z"}
            ]},
            {"name": "Claude and GPT models", "buckets": [
                {"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1},
                {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1}
            ]}
        ]}}
    }"#;
    let q = parse_agy_usage_json(raw).unwrap();
    let labels: Vec<_> = q.iter().map(|b| b.label.as_str()).collect();
    assert_eq!(
        labels,
        ["Gemini 5h", "Gemini 7d", "Claude/GPT 5h", "Claude/GPT 7d"]
    );
    assert!(
        q.iter()
            .all(|b| b.remaining_pct == Some(100.0) && !b.disabled)
    );
    assert_eq!(q[0].resets_at.as_deref(), Some("2026-12-13T18:53:52Z"));
    assert_eq!(q[1].resets_at.as_deref(), Some("2026-12-19T21:54:19Z"));
    assert_eq!(q[2].resets_at, None);
    assert_eq!(q[3].resets_at, None);
}

#[test]
fn agy_json_distinguishes_disabled_and_unknown() {
    let raw = r#"{"command":{"data":{"groups":[
        {"name":"Claude and GPT models","buckets":[
            {"id":"3p-5h","window":"5h","disabled":true},
            {"window":"weekly","reset_time":""},
            {"name":"Daily Limit Remaining","status":"DISABLED"},
            {"name":"Monthly Limit Remaining","value":"disabled"}
        ]},
        {"name":"Gemini Models","buckets":[
            {"name":"Five Hour Limit Remaining","remaining_fraction":0.25},
            {"window":"weekly","remaining_fraction":1.1}
        ]}
    ]}}}"#;
    let q = parse_agy_usage_json(raw).unwrap();
    assert_eq!(q[0].label, "Claude/GPT 5h");
    assert!(q[0].disabled && q[2].disabled && q[3].disabled);
    assert_eq!(q[0].remaining_pct, None);
    assert!(!q[1].disabled);
    assert_eq!(q[1].remaining_pct, None);
    assert_eq!(q[1].resets_at, None);
    assert_eq!(q[4].label, "Gemini 5h");
    assert_eq!(q[4].remaining_pct, Some(25.0));
    assert_eq!(q[5].remaining_pct, Some(100.0));
}

#[test]
fn agy_json_disabled_marker_wins_over_fraction() {
    // Live shape: a 5h window suspended by a hit weekly limit still reports fraction 1.
    let raw = r#"{"command":{"data":{"groups":[{"name":"Claude and GPT models","buckets":[
        {"id":"3p-weekly","window":"weekly","remaining_fraction":0,"reset_time":"2026-12-16T11:31:56Z"},
        {"id":"3p-5h","window":"5h","disabled":true,"remaining_fraction":1}
    ]}]}},"usage":{"input_tokens":0}}"#;
    let q = parse_agy_usage_json(raw).unwrap();
    assert_eq!(q[0].label, "Claude/GPT 5h");
    assert!(q[0].disabled);
    assert_eq!(q[0].remaining_pct, None);
    assert_eq!(q[1].remaining_pct, Some(0.0));
}

#[test]
fn agy_json_falls_back_to_response_without_groups() {
    let raw = r#"{"response":"Gemini Models\tWeekly Limit Remaining\t42%\t\n"}"#;
    let q = parse_agy_usage_json(raw).unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].label, "Gemini 7d");
    assert_eq!(q[0].remaining_pct, Some(42.0));
}

#[test]
fn agy_json_rejects_plain_tsv() {
    assert_eq!(
        parse_agy_usage_json("Gemini Models\tWeekly Limit Remaining\t42%"),
        None
    );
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
    let text = format_account_usage_text(&[row], NOW, false);
    assert!(
        text.starts_with("efe (claude) [enabled] (stale)\n"),
        "{text}"
    );
    assert!(!text.contains("quota:"), "{text}");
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
    let text = format_account_usage_text(&report, NOW, false);
    assert!(text.contains("  quota: quota unavailable: no_credentials\n"));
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
    let compact = format_account_usage_text(std::slice::from_ref(&row), now, false);
    assert!(!compact.contains("Local"), "{compact}");
    assert!(!compact.contains("Routing"), "{compact}");
    assert!(compact.contains("100% left") && compact.contains("rate-limited"));

    let text = format_account_usage_text(&[row], now, true);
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

#[test]
fn agy_quota_groups_render_as_separate_blocks() {
    let bucket = |label: &str, pct: f64| QuotaBucket {
        label: label.to_string(),
        remaining_pct: Some(pct),
        resets_at: None,
        disabled: false,
        detail: None,
    };
    let row = AccountUsage {
        name: "g".to_string(),
        backend: Agy,
        enabled: true,
        tags: BTreeSet::new(),
        last_5h: UsageWindow::default(),
        day: UsageWindow::default(),
        week: UsageWindow::default(),
        cooldown_until: None,
        native: None,
        quotas: vec![
            bucket("Gemini 5h", 100.0),
            bucket("Gemini 7d", 50.0),
            bucket("Claude/GPT 5h", 100.0),
            bucket("Claude/GPT 7d", 0.0),
        ],
        provider_label: None,
        priority: DEFAULT_PRIORITY,
        quota_note: None,
    };
    let text = format_account_usage_text(&[row], NOW, false);
    let expected = concat!(
        "g (agy/gemini) [enabled]\n",
        "  Gemini 5h         [██████████] 100% left\n",
        "  Gemini 7d         [█████░░░░░]  50% left\n",
        "g (agy/claude) [enabled]\n",
        "  Claude/GPT 5h     [██████████] 100% left\n",
        "  Claude/GPT 7d     [░░░░░░░░░░]   0% left\n",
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
    let text = format_account_usage_text(&[row(true)], NOW, false);
    assert_eq!(
        text,
        concat!(
            "opencode/deepseek (opencode) [enabled]\n",
            "  DeepSeek Balance  $0.72 USD (topped up: $0.72, granted: $0.00)\n",
        )
    );
    let text = format_account_usage_text(&[row(false)], NOW, false);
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
    // Enabled idle accounts never spawn host CLIs under `cfg!(test)`.
    enabled(&store, "claude-idle", Claude);
    enabled(&store, "agy-idle", Agy);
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
        AccountIsolationMode::Strict,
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
    assert_eq!(model_class(Some("gemini-helium")), "helium");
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
    // Cold allocation is weighted rendezvous, so do not assume which account it picks.
    let bound = first.account.as_ref().expect("account").name.clone();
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
    // and is re-allocated by weighted rendezvous: deterministic per key, so the same account again.
    let after_ttl = pick_cr_at(
        &store,
        BackendPreset::Claude,
        Some(&h),
        t0 + 1400,
        tuning,
        &[],
    );
    // Weighted rendezvous has no RR rotation: the same key maps to the same account again.
    assert_eq!(after_ttl.account.as_ref().unwrap().name, bound);
}

#[test]
fn cache_robin_legacy_unweighted_round_robin_across_cold_keys_and_skips_low_quota() {
    // Legacy regression: with weighting off, cold keys follow the round-robin counter.
    let (dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    // `b` is below 10%, so cold allocations skip `b` when `a` and `c` are healthy/unknown.
    seed_fresh(&store, "a", 85.0);
    seed_fresh(&store, "b", 5.0);
    seed_fresh(&store, "c", 70.0);

    // Weighting off: legacy round-robin cold allocation.
    let tuning = CacheRobinTuning {
        weighted: false,
        ..CacheRobinTuning::default()
    };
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
fn cache_robin_weighted_cold_keys_skip_low_quota_and_split_model_classes() {
    let (dir, store) = temp_store();
    for name in ["a", "b", "c"] {
        enabled(&store, name, Claude);
    }
    let now = now_secs();
    seed_quota(&store, "a", now, claude_buckets(85.0, 100.0));
    seed_quota(&store, "b", now, claude_buckets(5.0, 100.0));
    seed_quota(&store, "c", now, claude_buckets(70.0, 100.0));

    let tuning = CacheRobinTuning::default();
    for name in ["p1", "p2", "p3", "p4"] {
        let h = hint_for(&dir.path().join(name), Some("opus"), None);
        let picked = pick_cr_at(&store, BackendPreset::Claude, Some(&h), now, tuning, &[]);
        // b (5%) is below low_quota_pct, so it is outside the active pool while a and c are healthy.
        assert_ne!(picked.account.as_ref().unwrap().name, "b");
    }

    // Different model classes on the same cwd get distinct affinity keys. Only the keys are
    // asserted: the accounts may coincide under rendezvous.
    let same_cwd = dir.path().join("shared");
    let h_sonnet = hint_for(&same_cwd, Some("sonnet"), None);
    let h_haiku = hint_for(&same_cwd, Some("haiku"), None);
    assert_ne!(
        affinity_key(Claude, Some(&h_sonnet)),
        affinity_key(Claude, Some(&h_haiku))
    );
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

    // First 4 concurrent leases hit the primary bound account (whichever cold rendezvous chose).
    let mut primary_leases = Vec::new();
    let mut primary = String::new();
    for i in 0..4 {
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
        let name = sel.account.as_ref().unwrap().name.clone();
        if i == 0 {
            primary = name.clone();
        }
        assert_eq!(name, primary);
        primary_leases.push(sel);
    }

    // Load on the primary is 4 >= cap (4); next 3 overflow leases must deterministically pick the SAME
    // Rendezvous secondary (`!= primary`) while keeping `state.affinity[key].account == primary`.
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
        assert_ne!(name, primary);
        overflow_leases.push((name, sel));
    }
    let secondary = overflow_leases[0].0.clone();
    assert!(overflow_leases.iter().all(|(n, _)| *n == secondary));

    let state: super::State = store.load(super::STATE_FILE).expect("state");
    assert_eq!(state.affinity.get(&key).unwrap().account, primary);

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
    assert_eq!(recovered.account.unwrap().name, primary);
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
    // Cold allocation is weighted rendezvous: do not assume which account binds first.
    assert!(["a", "b", "c"].contains(&first.as_str()));

    // 429 / cooldown permanently migrates `state.affinity[key]` to a healthy replacement.
    note_failure(
        &store,
        &first,
        "HTTP 429 Too Many Requests, retry-after: 600",
    );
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
    assert_ne!(after_429, first);
    let state: super::State = store.load(super::STATE_FILE).expect("state");
    assert_eq!(state.affinity.get(&key).unwrap().account, after_429);

    // Fresh low quota (< 10%) on current primary while another eligible account is >= 10% (or
    // unknown) permanently migrates `state.affinity[key]`.
    seed_fresh(&store, &after_429, 4.0);
    let third = ["a", "b", "c"]
        .into_iter()
        .find(|n| *n != first && *n != after_429)
        .expect("third");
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
    // Weighted cold allocation does not advance the legacy round-robin counter.
    assert_eq!(state.affinity.len(), 1);
    assert!(state.round_robin.get("claude").is_none());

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
    // Weighting off: the legacy round-robin counter (1 -> "b") must still drive cold allocation.
    let legacy_tuning = CacheRobinTuning {
        weighted: false,
        ..CacheRobinTuning::default()
    };
    let picked = select_with_tuning(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h),
        legacy_tuning,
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

    // Pre-bind `proj` to whichever account cold allocation picks; `other` is the remaining one.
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
    let bound = first.account.as_ref().expect("bound").name.clone();
    let other = ["a", "b"]
        .into_iter()
        .find(|n| *n != bound)
        .expect("other")
        .to_string();

    let h_child = hint_for(&proj, Some("sonnet"), Some(other.as_str()));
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
    assert_eq!(child.account.unwrap().name, other);

    // Cross-family parent account (`g1` is Agy) is ignored for Claude and falls back to `bound`.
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
    assert_eq!(cross.account.unwrap().name, bound);

    // Cooling or excluded parent account is ignored and falls back to normal CacheRobin (`bound`).
    let excluded = select_with_hint(
        &store,
        BackendPreset::Claude,
        None,
        None,
        CacheRobin,
        &[other.clone()],
        Some(&h_child),
    )
    .expect("excluded parent");
    assert_eq!(excluded.account.unwrap().name, bound);

    note_failure(&store, &other, "rate limit, retry-after: 600");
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
    assert_eq!(cooled.account.unwrap().name, bound);

    // Verify async task-local propagation helper.
    let scoped =
        with_parent_account(Some("b".to_string()), async { current_parent_account() }).await;
    assert_eq!(scoped.as_deref(), Some("b"));
}

// ---- BUG-006: in-band quota warnings, exhausted snapshots, resume rebinding ----

const INDIVIDUAL_QUOTA: &str = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h9m7s.";

/// Three agy accounts: `murat-agy` and `mustafa-gemini` at priority 100, `efe-gemini` at 9999 (reserve).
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
    store
        .set_priority("efe-gemini", 9999)
        .expect("efe priority");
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

// ---- Weighted CacheRobin ----

/// Asserts two floats are equal within `1e-9`.
fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

/// Asserts every field of a [`CacheRobinSettings`] value.
fn assert_settings_fields(
    s: &CacheRobinSettings,
    weighted: bool,
    alpha_pct: u32,
    hours: u32,
    reserve: i32,
    parent_min_pct: u32,
) {
    assert_eq!(
        (
            s.weighted,
            s.urgency_alpha_pct,
            s.urgency_reference_hours,
            s.reserve_priority,
            s.parent_affinity_min_quota_pct
        ),
        (weighted, alpha_pct, hours, reserve, parent_min_pct)
    );
}

/// Formats a unix timestamp as UTC `YYYY-MM-DDTHH:MM:SSZ` (civil-from-days by Howard Hinnant).
fn iso_utc(unix: u64) -> String {
    let days = (unix / DAY) as i64;
    let secs = unix % DAY;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    )
}

/// A bucket whose reset is `reset_unix` (ISO-8601 UTC).
fn qb_reset(label: &str, pct: f64, reset_unix: u64) -> QuotaBucket {
    QuotaBucket {
        label: label.to_string(),
        remaining_pct: Some(pct),
        resets_at: Some(iso_utc(reset_unix)),
        disabled: false,
        detail: None,
    }
}

/// Smallest known window, mirroring `quota_score`.
fn min_of_windows(w: QuotaWindows) -> Option<f64> {
    [w.q5h, w.q7d].into_iter().flatten().reduce(f64::min)
}

/// One cache_robin pick; the lease is released before returning.
fn cr_pick_name(
    store: &AccountStore,
    hint: &AffinityHint,
    now: u64,
    tuning: CacheRobinTuning,
) -> String {
    pick_cr_at(store, BackendPreset::Claude, Some(hint), now, tuning, &[])
        .account
        .expect("account")
        .name
}

/// Index of the winning account for each key `k{i}` under weighted rendezvous.
fn rendezvous_winners(accounts: &[(&str, f64)], keys: usize) -> Vec<usize> {
    (0..keys)
        .map(|i| {
            let key = format!("k{i}");
            let mut best = (0, f64::NEG_INFINITY);
            for (idx, (name, weight)) in accounts.iter().enumerate() {
                let score = weighted_rendezvous_score(&key, name, *weight);
                if score > best.1 {
                    best = (idx, score);
                }
            }
            best.0
        })
        .collect()
}

/// Fraction of keys won by the account at `idx`.
fn share_of(winners: &[usize], idx: usize) -> f64 {
    winners.iter().filter(|w| **w == idx).count() as f64 / winners.len() as f64
}

#[test]
fn weighted_priority_factor_and_quota_factor_basics() {
    assert_close(priority_factor(100), 1.0);
    assert_close(priority_factor(50), 2.0);
    assert_close(priority_factor(200), 0.5);
    assert_close(priority_factor(0), 100.0);
    assert_close(priority_factor(-5), 100.0);

    assert_close(quota_factor(None), 1.0);
    assert_close(quota_factor(Some(&QuotaWindows::default())), 1.0);
    let both = QuotaWindows {
        q5h: Some(80.0),
        q7d: Some(30.0),
        reset_7d_at: None,
    };
    // The smaller window (7d = 30) wins.
    assert_close(quota_factor(Some(&both)), 0.30);
    let five_only = QuotaWindows {
        q5h: Some(40.0),
        ..QuotaWindows::default()
    };
    assert_close(quota_factor(Some(&five_only)), 0.4);
    let zero_week = QuotaWindows {
        q7d: Some(0.0),
        ..QuotaWindows::default()
    };
    assert_close(quota_factor(Some(&zero_week)), QUOTA_FACTOR_FLOOR);
    // NaN is not specified exactly; only require a finite, positive factor.
    let nan = QuotaWindows {
        q5h: Some(f64::NAN),
        ..QuotaWindows::default()
    };
    let f = quota_factor(Some(&nan));
    assert!(f.is_finite() && f > 0.0, "{f}");
}

#[test]
fn weighted_quota_windows_split_and_match_quota_score() {
    let claude = vec![
        qb("5h", Some(80.0)),
        qb("7d", Some(30.0)),
        qb("Opus 7d", Some(10.0)),
    ];
    let agy = vec![
        qb("Gemini 5h", Some(90.0)),
        qb("Gemini 7d", Some(60.0)),
        qb("Claude/GPT 5h", Some(10.0)),
        qb("Claude/GPT 7d", Some(40.0)),
    ];
    let cases: [(&[QuotaBucket], Option<&str>); 6] = [
        (&claude, None),
        (&claude, Some("opus")),
        (&claude, Some("sonnet")),
        (&agy, Some("gemini-4-hydrogen")),
        (&agy, None),
        (&agy, Some("claude-sonnet")),
    ];
    for (buckets, hint) in cases {
        let windows = quota_windows(buckets, hint);
        assert_eq!(
            min_of_windows(windows),
            quota_score(buckets, hint),
            "hint {hint:?}"
        );
    }

    assert_eq!(quota_windows(&claude, None).q5h, Some(80.0));
    assert_eq!(quota_windows(&claude, None).q7d, Some(30.0));
    assert_eq!(quota_windows(&claude, Some("opus")).q7d, Some(10.0));

    // Reset parsing: the binding 7d bucket is the one with the lowest remaining percentage.
    let t = NOW + 2 * DAY;
    let resets = vec![
        qb_reset("7d", 60.0, t + 3_600),
        qb_reset("Sonnet 7d", 30.0, t),
    ];
    let generic_only = quota_windows(&resets, None)
        .reset_7d_at
        .expect("generic reset");
    let binding = quota_windows(&resets, Some("sonnet"))
        .reset_7d_at
        .expect("binding reset");
    assert_eq!(generic_only - binding, 3_600);
    assert_eq!(binding, t);
}

#[test]
fn weighted_urgency_boost_neutral_and_capped() {
    let t = CacheRobinTuning::default();
    let at = |pct: f64, hours: u64| QuotaWindows {
        q5h: Some(100.0),
        q7d: Some(pct),
        reset_7d_at: Some(NOW + hours * 3_600),
    };

    // Neutral cases.
    assert_close(urgency_boost(None, NOW, &t), 1.0);
    let no_week = QuotaWindows {
        q5h: Some(50.0),
        q7d: None,
        reset_7d_at: Some(NOW + DAY),
    };
    assert_close(urgency_boost(Some(&no_week), NOW, &t), 1.0);
    let no_reset = QuotaWindows {
        q5h: Some(50.0),
        q7d: Some(50.0),
        reset_7d_at: None,
    };
    assert_close(urgency_boost(Some(&no_reset), NOW, &t), 1.0);
    let past = QuotaWindows {
        q5h: Some(50.0),
        q7d: Some(50.0),
        reset_7d_at: Some(NOW - 60),
    };
    assert_close(urgency_boost(Some(&past), NOW, &t), 1.0);
    // 100% left with exactly 168h to reset: required burn equals the reference burn.
    assert_close(urgency_boost(Some(&at(100.0, 168)), NOW, &t), 1.0);

    // 60% left with 12h to reset: the ratio is far above 1, so the boost is capped at 1 + alpha * 2.
    assert_close(urgency_boost(Some(&at(60.0, 12)), NOW, &t), 2.0);

    // 50% left with 48h to reset: ratio = (50 / 48) / (100 / 168), boost = 1 + 0.5 * (ratio - 1).
    let ratio: f64 = (50.0 / 48.0) / (100.0 / 168.0);
    let expected = 1.0 + 0.5 * (ratio - 1.0).clamp(0.0, 2.0);
    assert_close(urgency_boost(Some(&at(50.0, 48)), NOW, &t), expected);

    // Alpha 0 disables the boost entirely.
    let no_alpha = CacheRobinTuning {
        urgency_alpha: 0.0,
        ..t
    };
    assert_close(urgency_boost(Some(&at(60.0, 12)), NOW, &no_alpha), 1.0);
}

#[test]
fn weighted_rendezvous_is_proportional_to_weight() {
    let t = CacheRobinTuning::default();
    let w_hi = account_weight(50, None, NOW, &t).weight;
    let w_lo = account_weight(100, None, NOW, &t).weight;
    assert_close(w_hi, 2.0);
    assert_close(w_lo, 1.0);

    let winners = rendezvous_winners(&[("hi", w_hi), ("lo", w_lo)], 6_000);
    let share = share_of(&winners, 0);
    assert!((share - 2.0 / 3.0).abs() < 0.03, "share {share}");

    let equal = rendezvous_winners(&[("x", 1.0), ("y", 1.0), ("z", 1.0)], 6_000);
    for idx in 0..3 {
        let s = share_of(&equal, idx);
        assert!((s - 1.0 / 3.0).abs() < 0.03, "account {idx} share {s}");
    }
}

#[test]
fn weighted_rendezvous_is_deterministic_per_key() {
    for i in 0..500 {
        let key = format!("k{i}");
        let s1 = weighted_rendezvous_score(&key, "x", 1.5);
        let s2 = weighted_rendezvous_score(&key, "x", 1.5);
        assert_eq!(s1, s2);

        // Index of the winner (0 = x, 1 = y) for the given weights.
        let winner = |wx: f64, wy: f64| -> usize {
            let sx = weighted_rendezvous_score(&key, "x", wx);
            let sy = weighted_rendezvous_score(&key, "y", wy);
            usize::from(sy > sx)
        };
        let base = winner(2.0, 1.0);
        // Lowering the weight of the NON-winning account must not change the winner.
        let lowered = if base == 0 {
            winner(2.0, 0.25)
        } else {
            winner(0.25, 1.0)
        };
        assert_eq!(lowered, base, "key {key}");
    }
}

#[test]
fn weighted_urgency_boost_changes_the_winner() {
    let base = CacheRobinTuning::default();
    let no_boost = CacheRobinTuning {
        urgency_alpha: 0.0,
        ..base
    };
    // Same priority and quota; x resets in 160h, y in 12h (urgent, so boosted).
    let x = QuotaWindows {
        q5h: Some(100.0),
        q7d: Some(60.0),
        reset_7d_at: Some(NOW + 160 * 3_600),
    };
    let y = QuotaWindows {
        q5h: Some(100.0),
        q7d: Some(60.0),
        reset_7d_at: Some(NOW + 12 * 3_600),
    };
    let weight = |win: &QuotaWindows, tuning: &CacheRobinTuning| {
        account_weight(100, Some(win), NOW, tuning).weight
    };
    let keys = 3_000;
    let flat = rendezvous_winners(
        &[("x", weight(&x, &no_boost)), ("y", weight(&y, &no_boost))],
        keys,
    );
    let boosted = rendezvous_winners(&[("x", weight(&x, &base)), ("y", weight(&y, &base))], keys);

    let x_to_y = flat
        .iter()
        .zip(&boosted)
        .filter(|(f, b)| **f == 0 && **b == 1)
        .count();
    let y_to_x = flat
        .iter()
        .zip(&boosted)
        .filter(|(f, b)| **f == 1 && **b == 0)
        .count();
    assert!(x_to_y > 0, "some keys must move from x to y");
    // Only y's weight changes, and only upward, so no key may move away from y.
    assert_eq!(y_to_x, 0);
    assert!((share_of(&flat, 1) - 0.5).abs() < 0.04);
    assert!((share_of(&boosted, 1) - 2.0 / 3.0).abs() < 0.04);
}

#[test]
fn weighted_cold_allocation_end_to_end_follows_priority() {
    let (_dir, store) = temp_store();
    enabled(&store, "hi", Claude);
    enabled(&store, "lo", Claude);
    store.set_priority("hi", 50).expect("priority hi");
    let tuning = CacheRobinTuning::default();

    // Fixed, non-existent cwds keep the affinity keys (and thus the share) deterministic across
    // runs; a random tempdir prefix would make this statistical check flaky.
    let cwd = |i: usize| PathBuf::from(format!("/nonexistent-mh-weighted-test/p{i}"));
    let mut hi_count = 0usize;
    for i in 0..300 {
        let h = hint_for(&cwd(i), Some("sonnet"), None);
        if cr_pick_name(&store, &h, now_secs(), tuning) == "hi" {
            hi_count += 1;
        }
    }
    let share = hi_count as f64 / 300.0;
    assert!((share - 2.0 / 3.0).abs() < 0.07, "hi share {share}");

    // A repeated cwd stays on its binding.
    let h0 = hint_for(&cwd(0), Some("sonnet"), None);
    let first = cr_pick_name(&store, &h0, now_secs(), tuning);
    let again = cr_pick_name(&store, &h0, now_secs(), tuning);
    assert_eq!(first, again);

    let state: super::State = store.load(super::STATE_FILE).expect("state");
    assert!(state.round_robin.get("claude").is_none());
}

#[test]
fn weighted_stale_or_missing_quota_is_neutral() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    let now = now_secs();
    // Fetched 31 minutes ago: older than the 30 minute freshness window.
    seed_quota(&store, "a", now - 31 * 60, claude_buckets(5.0, 5.0));
    assert!(!fresh_quota_windows_for_model(&store, now, None).contains_key("a"));

    let rows = explain_cache_robin(&store, Claude, None, now, CacheRobinTuning::default())
        .expect("explain");
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_close(row.breakdown.quota_factor, 1.0);
        assert_close(row.breakdown.urgency_boost, 1.0);
        assert_close(row.breakdown.weight, priority_factor(row.priority));
        assert!(row.in_pool, "{}", row.name);
    }
    let total: f64 = rows.iter().map(|r| r.share_pct).sum();
    assert!((total - 100.0).abs() < 1e-6, "total share {total}");
}

#[test]
fn role_candidate_weights_use_stale_quota() {
    let (_dir, store) = temp_store();
    enabled(&store, "stale", Claude);
    enabled(&store, "fresh", Claude);
    let tuning = CacheRobinTuning::default();
    let evaluate = |pinned_account: Option<&str>| {
        evaluate_account_candidate_in_store(
            Some(&store),
            Claude,
            Some("sonnet"),
            pinned_account,
            NOW,
            &tuning,
        )
    };

    assert_close(evaluate(Some("stale")).score, 1.0);
    seed_quota(
        &store,
        "stale",
        NOW - QUOTA_MAX_AGE_SECS - 1,
        claude_buckets(94.0, 28.0),
    );
    seed_quota(&store, "fresh", NOW, claude_buckets(95.0, 95.0));

    let stale = evaluate(Some("stale"));
    let fresh = evaluate(Some("fresh"));
    assert_close(stale.score, 0.28);
    assert_close(fresh.score, 0.95);
    assert!(fresh.score > stale.score);
    assert_eq!(evaluate(None).best_account.as_deref(), Some("fresh"));
}

#[test]
fn weighted_reserve_used_only_when_no_non_reserve_is_healthy() {
    let (dir, store) = temp_store();
    for name in ["a", "b", "r"] {
        enabled(&store, name, Claude);
    }
    store.set_priority("r", 9999).expect("reserve priority");
    let tuning = CacheRobinTuning::default();
    let now = now_secs();

    // Healthy non-reserve accounts exist: cold cwds never land on the reserve.
    for i in 0..40 {
        let h = hint_for(&dir.path().join(format!("c{i}")), Some("sonnet"), None);
        assert_ne!(cr_pick_name(&store, &h, now, tuning), "r", "cwd c{i}");
    }

    // Both non-reserve accounts are unhealthy (5% in the 5h window): the reserve is the only pool.
    seed_quota(&store, "a", now, claude_buckets(5.0, 100.0));
    seed_quota(&store, "b", now, claude_buckets(5.0, 100.0));
    let fallback: Vec<String> = (0..20)
        .map(|i| {
            let h = hint_for(&dir.path().join(format!("f{i}")), Some("sonnet"), None);
            cr_pick_name(&store, &h, now, tuning)
        })
        .collect();
    assert!(fallback.iter().all(|n| n == "r"), "{fallback:?}");

    // Reserve release: `a` recovers, so the reserve-bound cwd `f0` migrates off `r` to `a`.
    seed_quota(&store, "a", now, claude_buckets(90.0, 100.0));
    let h_f0 = hint_for(&dir.path().join("f0"), Some("sonnet"), None);
    assert_eq!(cr_pick_name(&store, &h_f0, now, tuning), "a");

    // With weighting off the reserve rule is inactive: legacy round-robin reaches `r`.
    let (legacy_dir, legacy_store) = temp_store();
    for name in ["a", "b", "r"] {
        enabled(&legacy_store, name, Claude);
    }
    legacy_store
        .set_priority("r", 9999)
        .expect("reserve priority");
    let legacy = CacheRobinTuning {
        weighted: false,
        ..CacheRobinTuning::default()
    };
    let legacy_picks: Vec<String> = (0..30)
        .map(|i| {
            let h = hint_for(
                &legacy_dir.path().join(format!("l{i}")),
                Some("sonnet"),
                None,
            );
            cr_pick_name(&legacy_store, &h, now, legacy)
        })
        .collect();
    assert!(legacy_picks.iter().any(|n| n == "r"), "{legacy_picks:?}");
}

#[test]
fn weighted_cap_scales_with_weight_share() {
    let t = CacheRobinTuning::default(); // min_cap = 4, overload_factor = 1.25
    // Equal weights (1 of 3) reproduce the legacy formula: ceil(1.25 * 21 / 3) = 9.
    assert_eq!(weighted_cap(20, 1.0, 3.0, &t), 9);
    // Double share: ceil(1.25 * 21 * 2 / 3) = 18.
    assert_eq!(weighted_cap(20, 2.0, 3.0, &t), 18);
    // A tiny share never drops below min_cap.
    assert_eq!(weighted_cap(20, 0.01, 3.0, &t), t.min_cap);
    // With min_cap 0 and zero weight the cap is still at least 1.
    let no_floor = CacheRobinTuning { min_cap: 0, ..t };
    assert!(weighted_cap(0, 0.0, 3.0, &no_floor) >= 1);
}

#[test]
fn cache_robin_settings_serde_defaults_and_legacy_settings_load() {
    let d = CacheRobinSettings::default();
    assert_settings_fields(&d, true, 50, 168, 9999, 25);
    assert!(d.is_default());

    let parsed: CacheRobinSettings = serde_json::from_str("{}").expect("empty object");
    assert_settings_fields(&parsed, true, 50, 168, 9999, 25);

    let partial: CacheRobinSettings =
        serde_json::from_str(r#"{"urgency_alpha_pct": 80}"#).expect("partial");
    assert_settings_fields(&partial, true, 80, 168, 9999, 25);

    // A legacy settings file without a cache_robin section loads with the defaults.
    let settings: crate::settings::HarnessSettings =
        serde_json::from_str(r#"{"account_strategy":"cache_robin"}"#).expect("legacy settings");
    assert_settings_fields(&settings.cache_robin, true, 50, 168, 9999, 25);
    // A default section is not written back out.
    let json =
        serde_json::to_value(crate::settings::HarnessSettings::default()).expect("serialize");
    assert!(json.get("cache_robin").is_none(), "{json}");

    assert_eq!(
        CacheRobinTuning::from_settings(&d),
        CacheRobinTuning::default()
    );
    let custom = CacheRobinSettings {
        weighted: false,
        urgency_alpha_pct: 80,
        urgency_reference_hours: 24,
        reserve_priority: 300,
        parent_affinity_min_quota_pct: 40,
    };
    let t = CacheRobinTuning::from_settings(&custom);
    assert!(!t.weighted);
    assert_close(t.urgency_alpha, 0.8);
    assert_close(t.reference_burn_pct_per_hour, 100.0 / 24.0);
    assert_eq!(t.reserve_priority, 300);
    assert_close(t.parent_affinity_min_quota_pct, 40.0);

    let default_tuning = CacheRobinTuning::default();
    assert!(is_reserve(9999, &default_tuning));
    assert!(!is_reserve(200, &default_tuning));
    assert!(!is_reserve(199, &default_tuning));
    let off = CacheRobinTuning {
        weighted: false,
        ..default_tuning
    };
    assert!(!is_reserve(500, &off));
}

#[test]
fn weighted_explain_and_format_mentions_weights() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    store.set_priority("b", 50).expect("priority b");
    let now = now_secs();
    // `a` has fresh quota with a 7d window resetting soon; `b` has no snapshot.
    seed_quota(
        &store,
        "a",
        now,
        vec![qb("5h", Some(80.0)), qb_reset("7d", 50.0, now + 10 * 3_600)],
    );

    let tuning = CacheRobinTuning::default();
    let rows = explain_cache_robin(&store, Claude, None, now, tuning).expect("explain");
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    // Sorted by (priority, name): b (50) before a (100).
    assert_eq!(names, ["b", "a"]);
    let text = format_cache_robin_weights(Claude, &rows, &tuning);
    for name in ["a", "b"] {
        assert!(text.contains(name), "{text}");
    }
    assert!(text.contains("cache_robin"), "{text}");

    let off = CacheRobinTuning {
        weighted: false,
        ..tuning
    };
    let off_rows = explain_cache_robin(&store, Claude, None, now, off).expect("explain off");
    let off_text = format_cache_robin_weights(Claude, &off_rows, &off);
    assert!(off_text.contains("weighting off"), "{off_text}");
}

#[test]
fn explain_cache_robin_agy_splits_gemini_and_claude_gpt_groups_without_contradiction() {
    let (_dir, store) = temp_store();
    enabled(&store, "efe-gemini", Agy);
    enabled(&store, "murat-agy", Agy);
    let now = now_secs();
    seed_quota(
        &store,
        "efe-gemini",
        now,
        vec![
            qb_reset("Gemini 5h", 100.0, now + 3 * 3600),
            qb_reset("Gemini 7d", 0.0, now + 24 * 3600),
            qb_reset("Claude/GPT 5h", 100.0, now + 3 * 3600),
            qb_reset("Claude/GPT 7d", 100.0, now + 7 * 86_400),
        ],
    );
    seed_quota(
        &store,
        "murat-agy",
        now,
        vec![
            qb_reset("Gemini 5h", 90.0, now + 3 * 3600),
            qb_reset("Gemini 7d", 40.0, now + 7 * 86_400),
            qb_reset("Claude/GPT 5h", 100.0, now + 3 * 3600),
            qb_reset("Claude/GPT 7d", 75.0, now + 7 * 86_400),
        ],
    );

    let tuning = CacheRobinTuning::default();
    let gem_rows =
        explain_cache_robin(&store, Agy, Some("gemini-4-hydrogen"), now, tuning).expect("gemini");
    let efe_gem = gem_rows.iter().find(|r| r.name == "efe-gemini").unwrap();
    assert_eq!(efe_gem.q7d, Some(0.0));
    assert_eq!(efe_gem.note, "exhausted");
    assert!(!efe_gem.in_pool);
    let murat_gem = gem_rows.iter().find(|r| r.name == "murat-agy").unwrap();
    assert_eq!(murat_gem.q7d, Some(40.0));
    assert!(murat_gem.in_pool);

    let cg_rows =
        explain_cache_robin(&store, Agy, Some("sonnet"), now, tuning).expect("claude/gpt");
    let efe_cg = cg_rows.iter().find(|r| r.name == "efe-gemini").unwrap();
    assert_eq!(efe_cg.q5h, Some(100.0));
    assert_eq!(efe_cg.q7d, Some(100.0));
    assert_eq!(efe_cg.note, "pool");
    assert!(efe_cg.in_pool);

    // Per-group cooldown cools only the affected group in the routing table.
    super::note_failure_for_model(
        &store,
        "murat-agy",
        Some("gemini-4-hydrogen"),
        "quota exhausted; Resets in 30m",
    );
    let gem_after =
        explain_cache_robin(&store, Agy, Some("gemini-4-hydrogen"), now, tuning).expect("gemini2");
    assert_eq!(
        gem_after
            .iter()
            .find(|r| r.name == "murat-agy")
            .unwrap()
            .note,
        "cooling"
    );
    let cg_after = explain_cache_robin(&store, Agy, Some("sonnet"), now, tuning).expect("cg2");
    assert_eq!(
        cg_after
            .iter()
            .find(|r| r.name == "murat-agy")
            .unwrap()
            .note,
        "pool"
    );
    let rendered = super::format_cache_robin_weights_titled("agy / claude/gpt", &cg_after, &tuning);
    assert!(rendered.contains("agy / claude/gpt"), "{rendered}");
}

#[tokio::test]
async fn plan_account_launch_with_store_selects_cache_robin_and_releases_leases_on_drop() {
    let (dir, store) = temp_store();
    enabled(&store, "acc-a", Claude);
    enabled(&store, "acc-b", Claude);
    let proj = dir.path().join("proj");
    fs::create_dir_all(&proj).expect("mkdir");
    let hint = AffinityHint {
        cwd: Some(proj.clone()),
        model: Some("sonnet".to_string()),
        parent_account: None,
    };
    let key = affinity_key(Claude, Some(&hint));

    let planned = plan_account_launch_with_store(
        &store,
        CacheRobin,
        BackendPreset::Claude,
        Some("sonnet"),
        None,
        None,
        Some(&proj),
        None,
        "claude".to_string(),
        vec!["acp".to_string()],
    )
    .await
    .expect("planned");

    let chosen = planned.account.clone().expect("selected account");
    assert!(chosen == "acc-a" || chosen == "acc-b", "{chosen}");
    assert!(planned.lease.is_some());
    assert_eq!(planned.strategy, CacheRobin);
    assert_eq!(planned.rebound_from, None);
    assert_eq!(in_flight_count(&store, &chosen), 1);
    assert_eq!(affinity_live_count(&store, &key), 1);

    drop(planned);
    assert_eq!(in_flight_count(&store, &chosen), 0);
    assert_eq!(affinity_live_count(&store, &key), 0);
}

#[tokio::test]
async fn plan_account_launch_with_store_scrubs_env_and_handles_agy_bwrap_policy() {
    let (dir, store) = temp_store();
    enabled(&store, "c1", Claude);
    enabled(&store, "g1", Agy);

    let claude_plan = plan_account_launch_with_store(
        &store,
        CacheRobin,
        BackendPreset::Claude,
        None,
        Some("c1"),
        None,
        Some(dir.path()),
        None,
        "claude".to_string(),
        vec!["acp".to_string()],
    )
    .await
    .expect("claude plan");
    assert_eq!(claude_plan.account.as_deref(), Some("c1"));
    assert!(claude_plan.plan.env_remove.contains(&"ANTHROPIC_API_KEY"));
    assert!(
        claude_plan
            .plan
            .env_remove
            .contains(&"ANTHROPIC_AUTH_TOKEN")
    );
    assert!(
        claude_plan
            .plan
            .env_remove
            .contains(&"CLAUDE_CODE_OAUTH_TOKEN")
    );
    let expected_dir = store.home("c1").to_string_lossy().into_owned();
    assert!(
        claude_plan
            .plan
            .env_set
            .contains(&("CLAUDE_CONFIG_DIR".to_string(), expected_dir))
    );
    assert!(
        claude_plan
            .plan
            .env_set
            .contains(&("MH_ACCOUNT".to_string(), "c1".to_string()))
    );
    drop(claude_plan);

    let agy_res = plan_account_launch_with_store(
        &store,
        CacheRobin,
        BackendPreset::Agy,
        None,
        Some("g1"),
        None,
        Some(dir.path()),
        None,
        "agy".to_string(),
        vec!["acp".to_string()],
    )
    .await;
    let bwrap_available = harness_core::tools::shell::bwrap_caps().await.available;
    if bwrap_available {
        let agy_plan = agy_res.expect("agy plan with bwrap");
        assert_eq!(agy_plan.account.as_deref(), Some("g1"));
        assert!(agy_plan.plan.env_remove.contains(&"GEMINI_API_KEY"));
        assert!(agy_plan.plan.env_remove.contains(&"GOOGLE_API_KEY"));
        assert!(
            agy_plan
                .plan
                .env_remove
                .contains(&"GOOGLE_APPLICATION_CREDENTIALS")
        );
        assert!(agy_plan.plan.env_remove.contains(&"GOOGLE_CLOUD_PROJECT"));
        assert!(
            agy_plan
                .plan
                .env_set
                .contains(&("MH_ACCOUNT".to_string(), "g1".to_string()))
        );
    } else {
        let err = agy_res
            .expect_err("agy fails closed without bwrap")
            .to_string();
        assert!(err.contains("bubblewrap"), "{err}");
    }
}

#[tokio::test]
async fn plan_account_launch_with_store_falls_back_to_raw_when_family_empty() {
    let (_dir, store) = temp_store();
    let planned = plan_account_launch_with_store(
        &store,
        CacheRobin,
        BackendPreset::Claude,
        None,
        None,
        None,
        None,
        None,
        "claude".to_string(),
        vec!["acp".to_string()],
    )
    .await
    .expect("raw fallback");
    assert_eq!(planned.account, None);
    assert!(planned.lease.is_none());
    assert_eq!(planned.plan.program, "claude");
    assert_eq!(planned.plan.args, ["acp"]);
    assert!(planned.plan.env_set.is_empty());
    assert!(planned.plan.env_remove.is_empty());
}

#[tokio::test]
async fn plan_account_launch_disables_host_store_in_cfg_test() {
    let unpinned = plan_account_launch(
        BackendPreset::Claude,
        None,
        None,
        None,
        None,
        None,
        "claude".to_string(),
        vec!["acp".to_string()],
    )
    .await
    .expect("unpinned falls back to raw in cfg(test)");
    assert_eq!(unpinned.account, None);
    assert!(unpinned.lease.is_none());
    assert_eq!(unpinned.plan.program, "claude");

    let pinned_err = plan_account_launch(
        BackendPreset::Claude,
        None,
        Some("work"),
        None,
        None,
        None,
        "claude".to_string(),
        vec!["acp".to_string()],
    )
    .await
    .expect_err("pinned fails without host store in cfg(test)");
    assert!(
        pinned_err.to_string().contains("unit tests"),
        "{pinned_err}"
    );
}

#[test]
fn validate_pinned_account_rejects_invalid_and_unavailable_without_leaking_paths_or_peers() {
    let (dir, store) = temp_store();
    enabled(&store, "peer-claude", Claude);
    enabled(&store, "peer-agy", Agy);
    store
        .add("disabled-claude", Claude, BTreeSet::new())
        .expect("add disabled");

    let store_path = store.root().to_string_lossy().into_owned();
    let temp_path = dir.path().to_string_lossy().into_owned();

    let assert_hygienic = |err: anyhow::Error, checked: &str| {
        let msg = err.to_string();
        assert!(!msg.contains(&store_path), "leaked store path: {msg}");
        assert!(!msg.contains(&temp_path), "leaked temp path: {msg}");
        assert!(!msg.contains('/'), "leaked slash/path: {msg}");
        for peer in ["peer-claude", "peer-agy", "disabled-claude"] {
            if peer != checked {
                assert!(!msg.contains(peer), "leaked peer account {peer}: {msg}");
            }
        }
    };

    // Unknown account
    let err =
        validate_pinned_account(&store, BackendPreset::Claude, "missing").expect_err("unknown");
    assert_hygienic(err, "missing");

    // Disabled account
    let err = validate_pinned_account(&store, BackendPreset::Claude, "disabled-claude")
        .expect_err("disabled");
    assert_hygienic(err, "disabled-claude");

    // Wrong family
    let err = validate_pinned_account(&store, BackendPreset::Claude, "peer-agy")
        .expect_err("wrong family");
    assert_hygienic(err, "peer-agy");

    // Invalid names (traversal, uppercase, reserved, spaces)
    for bad in ["../escape", "/tmp/secret", "Upper", "default", "bad name"] {
        let err =
            validate_pinned_account(&store, BackendPreset::Claude, bad).expect_err("invalid name");
        assert_eq!(err.to_string(), "invalid account name", "bad={bad}");
        assert_hygienic(err, bad);
    }

    // Valid enabled account succeeds
    let ok = validate_pinned_account(&store, BackendPreset::Claude, "peer-claude")
        .expect("valid pinned account");
    assert_eq!(ok.name, "peer-claude");
}

#[test]
fn note_failure_capped_bounds_inferred_cooldown_without_changing_uncapped() {
    let (_dir, store) = temp_store();
    enabled(&store, "a", Claude);
    enabled(&store, "b", Claude);
    let cap = Duration::from_secs(15 * 60);

    let before = now_secs();
    note_failure_capped(&store, "a", "HTTP 429 rate limit, retry-after: 604800", cap);
    let after = now_secs();
    let until_a = store
        .summaries()
        .expect("summaries")
        .into_iter()
        .find(|s| s.name == "a")
        .and_then(|s| s.cooldown_until)
        .expect("capped cooldown");
    assert!(
        until_a >= before + 15 * 60 && until_a <= after + 15 * 60,
        "expected capped cooldown in [{}..={}], got {until_a}",
        before + 15 * 60,
        after + 15 * 60
    );

    // Shorter reset hints stay below the cap.
    note_failure_capped(&store, "b", "HTTP 429 rate limit, retry-after: 120", cap);
    let after_b = now_secs();
    let until_b = store
        .summaries()
        .expect("summaries")
        .into_iter()
        .find(|s| s.name == "b")
        .and_then(|s| s.cooldown_until)
        .expect("short cooldown");
    assert!(
        until_b >= before + 120 && until_b <= after_b + 120,
        "expected ~120s cooldown, got {until_b}"
    );

    // Uncapped `note_failure` preserves local multi-day cooldown behaviour.
    note_failure(&store, "a", "HTTP 429 rate limit, retry-after: 86400");
    let until_uncapped = store
        .summaries()
        .expect("summaries")
        .into_iter()
        .find(|s| s.name == "a")
        .and_then(|s| s.cooldown_until)
        .expect("uncapped cooldown");
    assert!(
        until_uncapped >= before + 86_400,
        "expected uncapped 1d cooldown, got {until_uncapped}"
    );
}

#[test]
fn cache_robin_parent_account_respects_reserve_priority() {
    let (dir, store) = temp_store();
    for name in ["a", "b", "r"] {
        enabled(&store, name, Claude);
    }
    store.set_priority("r", 9999).expect("reserve priority");
    let tuning = CacheRobinTuning::default();
    let now = now_secs();

    // Healthy non-reserve candidates exist: a parent_account hint for reserve `r` is ignored.
    let h_reserve = hint_for(&dir.path().join("res-hint"), Some("sonnet"), Some("r"));
    let picked = cr_pick_name(&store, &h_reserve, now, tuning);
    assert_ne!(
        picked, "r",
        "reserve hint must not bypass healthy primaries"
    );

    // Non-reserve parent account hint still wins directly.
    let other = if picked == "a" { "b" } else { "a" };
    let h_primary = hint_for(&dir.path().join("res-hint"), Some("sonnet"), Some(other));
    assert_eq!(cr_pick_name(&store, &h_primary, now, tuning), other);

    // When all non-reserve accounts are unhealthy (5% quota), reserve hint is allowed.
    seed_quota(&store, "a", now, claude_buckets(5.0, 100.0));
    seed_quota(&store, "b", now, claude_buckets(5.0, 100.0));
    let h_fallback = hint_for(&dir.path().join("res-fallback"), Some("sonnet"), Some("r"));
    assert_eq!(cr_pick_name(&store, &h_fallback, now, tuning), "r");

    // With weighted=false, the reserve rule is inactive and legacy mode honors the hint.
    let (legacy_dir, legacy_store) = temp_store();
    for name in ["a", "b", "r"] {
        enabled(&legacy_store, name, Claude);
    }
    legacy_store
        .set_priority("r", 9999)
        .expect("reserve priority");
    let legacy = CacheRobinTuning {
        weighted: false,
        ..CacheRobinTuning::default()
    };
    let h_legacy = hint_for(
        &legacy_dir.path().join("res-legacy"),
        Some("sonnet"),
        Some("r"),
    );
    assert_eq!(cr_pick_name(&legacy_store, &h_legacy, now, legacy), "r");
}

#[tokio::test]
async fn cache_robin_parent_account_policy_auto_parent_spread_and_reserve() {
    let (dir, store) = temp_store();
    agy_trio(&store);
    let now = now_secs();
    let tuning = CacheRobinTuning::default();
    let agy_buckets =
        |q5h: f64, q7d: f64| vec![qb("Gemini 5h", Some(q5h)), qb("Gemini 7d", Some(q7d))];

    // Find a project directory whose cold weighted rendezvous prefers `mustafa-gemini` (when
    // `murat-agy` has low quota or equal quota) so non-shortcut picks deterministically land on
    // `mustafa-gemini` without colliding with `murat-agy`.
    seed_quota(&store, "murat-agy", now, agy_buckets(80.0, 80.0));
    seed_quota(&store, "mustafa-gemini", now, agy_buckets(90.0, 90.0));
    seed_quota(&store, "efe-gemini", now, agy_buckets(100.0, 100.0));
    let mut spread_proj = None;
    for i in 0..64 {
        let candidate = dir.path().join(format!("proj-{i}"));
        let h_none = hint_for(&candidate, Some("gemini-4-flash"), None);
        let picked = select_at(
            &store,
            BackendPreset::Agy,
            None,
            None,
            CacheRobin,
            &[],
            Some(&h_none),
            now,
            tuning,
        )
        .unwrap()
        .account
        .unwrap()
        .name;
        if picked == "mustafa-gemini" {
            spread_proj = Some(candidate);
            break;
        }
    }
    let proj = spread_proj.expect("expected a project routing to mustafa-gemini");

    // Pick a never-used cold project where `murat-agy` (20%) loses weighted rendezvous to
    // `mustafa-gemini` (90%), computed purely in memory so `state.affinity` stays cold.
    let w_murat_low = account_weight(
        100,
        Some(&QuotaWindows {
            q5h: Some(20.0),
            q7d: Some(80.0),
            reset_7d_at: None,
        }),
        now,
        &tuning,
    )
    .weight;
    let w_mustafa = account_weight(
        100,
        Some(&QuotaWindows {
            q5h: Some(90.0),
            q7d: Some(90.0),
            reset_7d_at: None,
        }),
        now,
        &tuning,
    )
    .weight;
    let cold_proj = (0..64)
        .map(|i| dir.path().join(format!("cold-proj-{i}")))
        .find(|p| {
            let k = affinity_key(Agy, Some(&hint_for(p, Some("gemini-4-flash"), None)));
            weighted_rendezvous_score(&k, "mustafa-gemini", w_mustafa)
                > weighted_rendezvous_score(&k, "murat-agy", w_murat_low)
        })
        .expect("expected a cold project favoring mustafa-gemini");

    let pick = |hint: &AffinityHint, t: CacheRobinTuning, policy: ParentAccountPolicy| {
        select_at_with_policy(
            &store,
            BackendPreset::Agy,
            None,
            None,
            CacheRobin,
            &[],
            Some(hint),
            now,
            t,
            policy,
        )
        .unwrap()
        .account
        .unwrap()
        .name
    };
    let h_murat = hint_for(&proj, Some("gemini-4-flash"), Some("murat-agy"));

    // 1) Comfortable parent (both 5h=80% and 7d=80% >= 25%):
    //    - Auto inherits `murat-agy`
    //    - Parent inherits `murat-agy`
    //    - Spread ignores parent hint and picks `mustafa-gemini`
    assert!(parent_account_is_comfortable(
        &store,
        "murat-agy",
        Some("gemini-4-flash"),
        25.0
    ));
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Auto),
        "murat-agy"
    );
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Parent),
        "murat-agy"
    );
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Spread),
        "mustafa-gemini"
    );

    // 2) Boundary: exact 25% on both 5h and 7d still passes `Auto`.
    seed_quota(&store, "murat-agy", now, agy_buckets(25.0, 25.0));
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Auto),
        "murat-agy"
    );

    // 3) Low 5h quota (`20%` < 25%, yet >= 10% `low_quota_pct` so still healthy):
    //    - Auto (including default select_with_hint!) skips parent shortcut -> `mustafa-gemini`
    //    - Parent keeps current behavior -> `murat-agy`
    //    - Spread -> `mustafa-gemini`
    seed_quota(&store, "murat-agy", now, agy_buckets(20.0, 80.0));
    assert!(!parent_account_is_comfortable(
        &store,
        "murat-agy",
        Some("gemini-4-flash"),
        25.0
    ));
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Auto),
        "mustafa-gemini"
    );
    assert_eq!(
        select_with_hint(
            &store,
            BackendPreset::Agy,
            None,
            None,
            CacheRobin,
            &[],
            Some(&h_murat),
        )
        .unwrap()
        .account
        .unwrap()
        .name,
        "mustafa-gemini"
    );
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Parent),
        "murat-agy"
    );
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Spread),
        "mustafa-gemini"
    );
    // A brand-new cold key under `Auto` with a low-quota parent routes straight to `mustafa-gemini`.
    let h_cold = hint_for(&cold_proj, Some("gemini-4-flash"), Some("murat-agy"));
    assert_eq!(
        pick(&h_cold, tuning, ParentAccountPolicy::Auto),
        "mustafa-gemini"
    );

    // 4) Low 7d quota (`5h=80%, 7d=15%`): Auto also falls back to spread, Parent sticks.
    seed_quota(&store, "murat-agy", now, agy_buckets(80.0, 15.0));
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Auto),
        "mustafa-gemini"
    );
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Parent),
        "murat-agy"
    );

    // 5) Configurable threshold: raising `parent_affinity_min_quota_pct` to 50 makes 40% spread.
    seed_quota(&store, "murat-agy", now, agy_buckets(40.0, 80.0));
    assert_eq!(
        pick(&h_murat, tuning, ParentAccountPolicy::Auto),
        "murat-agy"
    );
    let strict = CacheRobinTuning {
        parent_affinity_min_quota_pct: 50.0,
        ..tuning
    };
    assert_eq!(
        pick(&h_murat, strict, ParentAccountPolicy::Auto),
        "mustafa-gemini"
    );

    // 6) Task-local `with_parent_account_policy` propagates into `select_with_policy` / `select_with_hint`.
    assert_eq!(current_parent_account_policy(), ParentAccountPolicy::Auto);
    seed_quota(&store, "murat-agy", now, agy_buckets(20.0, 80.0));
    let forced_parent = with_parent_account_policy(ParentAccountPolicy::Parent, async {
        assert_eq!(current_parent_account_policy(), ParentAccountPolicy::Parent);
        select_with_hint(
            &store,
            BackendPreset::Agy,
            None,
            None,
            CacheRobin,
            &[],
            Some(&h_murat),
        )
        .unwrap()
        .account
        .unwrap()
        .name
    })
    .await;
    assert_eq!(forced_parent, "murat-agy");

    // 7) Reserve rule is kept across Auto and Parent: `efe-gemini` (priority 9999) never wins while
    //    a healthy non-reserve account (`mustafa-gemini`) exists.
    let h_reserve = hint_for(
        &dir.path().join("res-agy"),
        Some("gemini-4-flash"),
        Some("efe-gemini"),
    );
    assert_ne!(
        pick(&h_reserve, tuning, ParentAccountPolicy::Auto),
        "efe-gemini"
    );
    assert_ne!(
        pick(&h_reserve, tuning, ParentAccountPolicy::Parent),
        "efe-gemini"
    );

    // Only when all non-reserve accounts are unhealthy (< 10%) may the reserve win.
    seed_quota(&store, "murat-agy", now, agy_buckets(5.0, 80.0));
    seed_quota(&store, "mustafa-gemini", now, agy_buckets(5.0, 80.0));
    assert_eq!(
        pick(&h_reserve, tuning, ParentAccountPolicy::Auto),
        "efe-gemini"
    );
    assert_eq!(
        pick(&h_reserve, tuning, ParentAccountPolicy::Parent),
        "efe-gemini"
    );
    // Spread ignores the reserve parent hint too, and still selects `efe-gemini` here because
    // both non-reserves are unhealthy so `efe-gemini` is the sole healthy candidate in active_pool.
    let picked_via_select = select_with_policy(
        &store,
        BackendPreset::Agy,
        None,
        None,
        CacheRobin,
        &[],
        Some(&h_reserve),
        tuning,
        ParentAccountPolicy::Spread,
    )
    .unwrap()
    .account
    .unwrap()
    .name;
    assert_eq!(picked_via_select, "efe-gemini");
}

#[test]
fn classify_check_handles_claude_and_agy_outcomes() {
    // Claude logged in with ISO-8601 loginExpiresAt and extra PII fields (discarded).
    let claude_ok = r#"{
        "loggedIn": true,
        "authMethod": "oauth_token",
        "email": "user@example.com",
        "orgId": "org_12345",
        "loginExpiresAt": "2027-01-08T05:13:30.941Z"
    }"#;
    assert_eq!(
        classify_check(Claude, true, claude_ok),
        (true, Some(1_799_385_210))
    );

    // Claude logged in without loginExpiresAt.
    assert_eq!(
        classify_check(Claude, true, r#"{"loggedIn": true}"#),
        (true, None)
    );

    // Claude JSON preceded/followed by stderr noise still parses loginExpiresAt.
    let noisy = "warning: something\n{\"loggedIn\":true,\"loginExpiresAt\":\"2027-01-08T05:13:30.941Z\"}\ndone\n";
    assert_eq!(
        classify_check(Claude, true, noisy),
        (true, Some(1_799_385_210))
    );

    // Claude reporting loggedIn:false even on exit 0 => logged_in=false, no expiry.
    let logged_out = r#"{"loggedIn": false, "loginExpiresAt": "2027-01-08T05:13:30.941Z"}"#;
    assert_eq!(classify_check(Claude, true, logged_out), (false, None));
    assert_eq!(
        classify_check(Claude, true, "{\"loggedIn\":\n  false}"),
        (false, None)
    );

    // AGY success vs failure (never parses Claude expiry).
    assert_eq!(
        classify_check(
            Agy,
            true,
            "Gemini Models\tFive Hour\t100%\t2027-01-08T05:13:30.941Z"
        ),
        (true, None)
    );
    assert_eq!(
        classify_check(Agy, false, "token revoked / login failed"),
        (false, None)
    );

    // Garbage detail: never panics; bad loginExpiresAt ignored; failure => logged_in=false.
    assert_eq!(
        classify_check(
            Claude,
            true,
            r#"{"loggedIn":true,"loginExpiresAt":"not-an-iso-date"}"#
        ),
        (true, None)
    );
    assert_eq!(classify_check(Claude, true, "<<<garbage>>>"), (true, None));
    assert_eq!(
        classify_check(Claude, false, "<<<garbage>>>"),
        (false, None)
    );
}

#[tokio::test]
async fn probe_account_health_is_noop_in_tests_even_with_enabled_accounts() {
    let (_dir, store) = temp_store();
    let _acc = enabled(&store, "work", Claude);
    let results: Vec<AccountHealth> = probe_account_health(&store).await;
    assert!(results.is_empty());
}

#[test]
fn account_family_roundtrip_and_ages() {
    use clap::ValueEnum;

    assert_eq!(
        AccountBackend::from_preset(BackendPreset::Codex),
        Some(Chatgpt)
    );
    assert_eq!(AccountBackend::from_preset(BackendPreset::OpenCode), None);
    assert_eq!(AccountBackend::from_preset(BackendPreset::Custom), None);
    assert_eq!(Chatgpt.label(), "chatgpt");
    assert_eq!(
        AccountBackend::from_str("chatgpt", false).expect("clap value"),
        Chatgpt
    );
    assert_eq!(Claude.quota_max_age(), Duration::from_secs(120));
    assert_eq!(Chatgpt.quota_max_age(), Duration::from_secs(120));
    assert_eq!(Agy.quota_max_age(), Duration::from_secs(300));

    let serialized = serde_json::to_string(&Chatgpt).expect("serialize");
    assert_eq!(serialized, "\"chatgpt\"");
    assert_eq!(
        serde_json::from_str::<AccountBackend>(&serialized).expect("deserialize"),
        Chatgpt
    );

    let (_dir, store) = temp_store();
    fs::create_dir_all(store.root()).expect("mkdir root");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(store.root(), fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    let old_registry = serde_json::json!({
        "version": 1,
        "accounts": [
            {
                "name": "legacy-claude",
                "backend": "claude",
                "tags": [],
                "enabled": true,
                "created_at": 100
            },
            {
                "name": "oai",
                "backend": "chatgpt",
                "tags": ["plus"],
                "enabled": true,
                "created_at": 200
            }
        ]
    });
    fs::write(
        store.root().join("registry.json"),
        serde_json::to_vec_pretty(&old_registry).unwrap(),
    )
    .expect("write registry");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            store.root().join("registry.json"),
            fs::Permissions::from_mode(0o600),
        )
        .expect("chmod registry");
    }
    let list = store.list().expect("load registry");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].priority, DEFAULT_PRIORITY);
    assert_eq!(list[1].backend, Chatgpt);
    assert!(validate_pinned_account(&store, BackendPreset::Codex, "oai").is_ok());
    assert!(validate_pinned_account(&store, BackendPreset::Codex, "legacy-claude").is_err());
    assert!(validate_pinned_account(&store, BackendPreset::Claude, "oai").is_err());
}

#[cfg(unix)]
#[test]
fn chatgpt_private_home_is_created_and_checked() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (dir, store) = temp_store();
    let acc = store
        .add("oai", Chatgpt, BTreeSet::new())
        .expect("add chatgpt");
    assert!(!acc.enabled);
    let home = store.home("oai");
    let codex_home = home.join("codex");
    assert_eq!(
        fs::metadata(&home).expect("meta").permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&codex_home)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let user_home = dir.path().join("home");
    build_plan(
        &store,
        Some(&acc),
        Some(&user_home),
        "codex".to_string(),
        Vec::new(),
        false,
        AccountIsolationMode::Dotfiles,
    )
    .expect("valid private dirs");

    // Wide permissions on `<home>/codex` must fail.
    fs::set_permissions(&codex_home, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    assert!(
        build_plan(
            &store,
            Some(&acc),
            Some(&user_home),
            "codex".to_string(),
            Vec::new(),
            false,
            AccountIsolationMode::Dotfiles,
        )
        .is_err()
    );

    // Symlinked `<home>/codex` must fail.
    fs::remove_dir(&codex_home).expect("rm codex");
    let target = dir.path().join("other");
    fs::create_dir(&target).expect("mkdir");
    symlink(&target, &codex_home).expect("symlink");
    assert!(
        build_plan(
            &store,
            Some(&acc),
            Some(&user_home),
            "codex".to_string(),
            Vec::new(),
            false,
            AccountIsolationMode::Dotfiles,
        )
        .is_err()
    );

    store.remove("oai").expect("remove chatgpt account");
    assert!(!home.exists());
    assert!(target.exists());
}

#[test]
fn chatgpt_named_plans_both_modes() {
    let (dir, store) = temp_store();
    let acc = enabled(&store, "oai", Chatgpt);
    let user_home = dir.path().join("home");
    let home = store.home("oai");
    let codex_home = home.join("codex");
    assert_ne!(home, codex_home);
    let root_str = store.root().to_str().expect("utf8").to_string();
    let codex_str = codex_home.to_str().expect("utf8").to_string();
    let user_codex_str = user_home.join(".codex").to_str().expect("utf8").to_string();

    // Dotfiles mode: direct execution with CODEX_HOME and shared env_remove.
    let dotfiles = build_plan(
        &store,
        Some(&acc),
        Some(&user_home),
        "codex-acp".to_string(),
        vec!["--flag".to_string()],
        false,
        AccountIsolationMode::Dotfiles,
    )
    .expect("dotfiles plan");
    assert_eq!(dotfiles.program, "codex-acp");
    assert_eq!(dotfiles.args, ["--flag"]);
    assert_eq!(dotfiles.label_program, "codex-acp");
    assert_eq!(dotfiles.label_args, ["--flag"]);
    assert!(
        dotfiles
            .env_set
            .contains(&("CODEX_HOME".to_string(), codex_str.clone()))
    );
    assert!(
        dotfiles
            .env_set
            .contains(&("MH_ACCOUNT".to_string(), "oai".to_string()))
    );
    assert_eq!(dotfiles.env_remove, NAMED_ENV_REMOVE);

    // Strict mode: wrapped in bwrap with masks + bind C C + tmpfs U/.codex.
    assert!(
        build_plan(
            &store,
            Some(&acc),
            Some(&user_home),
            "codex-acp".to_string(),
            Vec::new(),
            false,
            AccountIsolationMode::Strict,
        )
        .is_err()
    );
    let strict = build_plan(
        &store,
        Some(&acc),
        Some(&user_home),
        "codex-acp".to_string(),
        vec!["--flag".to_string()],
        true,
        AccountIsolationMode::Strict,
    )
    .expect("strict plan");
    assert_eq!(strict.program, "bwrap");
    assert_eq!(
        strict.args,
        vec![
            "--die-with-parent",
            "--unshare-pid",
            "--bind",
            "/",
            "/",
            "--dev-bind",
            "/dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            root_str.as_str(),
            "--bind",
            codex_str.as_str(),
            codex_str.as_str(),
            "--tmpfs",
            user_codex_str.as_str(),
            "--",
            "codex-acp",
            "--flag",
        ]
    );
    assert_eq!(strict.label_program, "codex-acp");
    assert_eq!(strict.label_args, ["--flag"]);
    assert!(
        strict
            .env_set
            .contains(&("CODEX_HOME".to_string(), codex_str))
    );
    assert!(
        strict
            .env_set
            .contains(&("MH_ACCOUNT".to_string(), "oai".to_string()))
    );
    assert_eq!(strict.env_remove, NAMED_ENV_REMOVE);
}

#[test]
fn chatgpt_status_matrix_and_classify_check() {
    let ok = chatgpt_status(true, "  Logged in using ChatGPT \n");
    assert!(ok.logged_in);
    assert_eq!(ok.detail, "Logged in using ChatGPT");
    assert_eq!(
        classify_check(Chatgpt, ok.logged_in, &ok.detail),
        (true, None)
    );
    // Verdict on its own line among warnings (codex prints it on stderr).
    let warned = chatgpt_status(true, "WARNING: proceeding\nLogged in using ChatGPT\n");
    assert!(warned.logged_in);

    for (success, stdout) in [
        (false, "Logged in using ChatGPT"),
        (true, "Logged in using an API key"),
        (false, "Not logged in"),
        (true, "Not logged in"),
        (true, "Logged in using ChatGPT\nLogged in using an API key"),
        (true, "sk-proj-SECRET-12345 /home/efe/.codex/auth.json"),
        (false, "stderr sk-proj-SECRET-12345"),
    ] {
        let rep = chatgpt_status(success, stdout);
        assert!(!rep.logged_in, "case ({success}, {stdout:?})");
        assert!(!rep.detail.contains("SECRET-12345"), "{}", rep.detail);
        assert!(!rep.detail.contains("/home/efe"), "{}", rep.detail);
        assert_eq!(
            classify_check(Chatgpt, rep.logged_in, &rep.detail),
            (false, None)
        );
    }
}

#[tokio::test]
async fn chatgpt_quota_fallback_preserves_timestamp() {
    let (_dir, store) = temp_store();
    let _acc = enabled(&store, "oai", Chatgpt);
    seed_quota(
        &store,
        "oai",
        NOW - 600,
        vec![QuotaBucket {
            label: "5h".to_string(),
            remaining_pct: Some(80.0),
            resets_at: None,
            disabled: false,
            detail: None,
        }],
    );

    // In cfg!(test), usage_report skips live I/O and keeps cached snapshot timestamp intact.
    let report = usage_report(&store, Some("oai")).await.expect("report");
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].native, None);
    let snap = load_quota_snapshots(&store)
        .get("oai")
        .cloned()
        .expect("cached snapshot");
    assert_eq!(snap.fetched_at, NOW - 600);

    let (buckets, note) = quota_view(with_cached_fallback(
        FetchOutcome::Unavailable(FetchFailure::Timeout),
        Some(&snap),
        NOW,
    ));
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0].remaining_pct, Some(80.0));
    assert_eq!(note.as_deref(), Some("stale (10m · timeout)"));
}

#[test]
fn failover_quota_refresh_trigger_and_stale_resets_at_handling() {
    let (_dir, store) = temp_store();
    // Single account: failover has nowhere to fail over, so no refresh is needed.
    enabled(&store, "a-agy", Agy);
    assert!(!should_refresh_quota_cache(
        &store, Failover, Agy, None, None, NOW
    ));

    // Add a second account -> missing snapshots trigger lightweight refresh for Failover.
    enabled(&store, "b-agy", Agy);
    assert!(should_refresh_quota_cache(
        &store, Failover, Agy, None, None, NOW
    ));
    // Pinned account never triggers refresh.
    assert!(!should_refresh_quota_cache(
        &store,
        Failover,
        Agy,
        Some("a-agy"),
        None,
        NOW
    ));

    // Fresh snapshots on both accounts -> no refresh needed.
    seed_quota(&store, "a-agy", NOW - 60, vec![qb("Gemini 5h", Some(80.0))]);
    seed_quota(&store, "b-agy", NOW - 60, vec![qb("Gemini 5h", Some(90.0))]);
    assert!(!should_refresh_quota_cache(
        &store, Failover, Agy, None, None, NOW
    ));

    // Snapshot older than Agy's quota_max_age (300s) -> Failover triggers lightweight refresh.
    seed_quota(
        &store,
        "a-agy",
        NOW - 360,
        vec![qb("Gemini 5h", Some(80.0))],
    );
    assert!(should_refresh_quota_cache(
        &store, Failover, Agy, None, None, NOW
    ));

    // Bound resume on an account with a stale snapshot triggers refresh when an alternative exists.
    bind_session(&store, "sess-agy", "a-agy").expect("bind");
    assert!(should_refresh_quota_cache(
        &store,
        Failover,
        Agy,
        None,
        Some("sess-agy"),
        NOW
    ));

    // Staleness handling in exhausted_accounts:
    // 1. Stale snapshot (> 30 min old) WITH future `resets_at` STILL counts as exhausted.
    let future_reset = "2027-01-01T00:00:00Z";
    let past_reset = "2020-01-01T00:00:00Z";
    let stale_time = NOW - 3600; // 60m old (> 30m QUOTA_MAX_AGE_SECS)
    seed_quota(
        &store,
        "a-agy",
        stale_time,
        vec![
            QuotaBucket {
                label: "Gemini 5h".to_string(),
                remaining_pct: Some(0.0),
                resets_at: Some(future_reset.to_string()),
                disabled: false,
                detail: None,
            },
            qb("Claude/GPT 5h", Some(100.0)),
        ],
    );
    seed_quota(&store, "b-agy", NOW - 30, vec![qb("Gemini 5h", Some(70.0))]);
    assert!(exhausted_accounts(&store, NOW, Some("gemini")).contains("a-agy"));
    assert!(!exhausted_accounts(&store, NOW, Some("sonnet")).contains("a-agy"));
    let picked = select_at(
        &store,
        BackendPreset::Agy,
        None,
        None,
        Failover,
        &[],
        Some(&AffinityHint {
            cwd: None,
            model: Some("gemini".to_string()),
            parent_account: None,
        }),
        NOW,
        CacheRobinTuning::default(),
    )
    .expect("failover select")
    .account
    .expect("account")
    .name;
    assert_eq!(picked, "b-agy");

    // 2. Fresh snapshot (< 30 min old) whose `resets_at` is already in the past is NO LONGER exhausted.
    seed_quota(
        &store,
        "a-agy",
        NOW - 60,
        vec![QuotaBucket {
            label: "Gemini 5h".to_string(),
            remaining_pct: Some(0.0),
            resets_at: Some(past_reset.to_string()),
            disabled: false,
            detail: None,
        }],
    );
    assert!(!exhausted_accounts(&store, NOW, Some("gemini")).contains("a-agy"));
    let recovered = select_at(
        &store,
        BackendPreset::Agy,
        None,
        None,
        Failover,
        &[],
        None,
        NOW,
        CacheRobinTuning::default(),
    )
    .expect("recovered select")
    .account
    .expect("account")
    .name;
    assert_eq!(recovered, "a-agy");

    // 3. Stale snapshot (> 30 min old) WITHOUT `resets_at` is ignored (not exhausted).
    seed_quota(
        &store,
        "a-agy",
        stale_time,
        vec![qb("Gemini 5h", Some(0.0))],
    );
    assert!(!exhausted_accounts(&store, NOW, Some("gemini")).contains("a-agy"));
}

#[tokio::test]
async fn cross_backend_resume_of_bound_session_selects_target_family_for_replay() {
    let (_dir, store) = temp_store();
    enabled(&store, "murat-agy", Agy);
    enabled(&store, "claude-a", Claude);
    enabled(&store, "claude-b", Claude);
    bind_session(&store, "agy-sess-1", "murat-agy").expect("bind");

    // `-r agy-sess-1 --backend claude` succeeds and picks a Claude account (no cross-family error).
    let sel = select(
        &store,
        BackendPreset::Claude,
        None,
        Some("agy-sess-1"),
        Failover,
        &[],
    )
    .expect("cross-backend resume must succeed");
    assert_eq!(
        sel.account.as_ref().map(|a| a.name.as_str()),
        Some("claude-a")
    );
    // Original binding stays intact so resuming back on agy still remembers its account.
    assert_eq!(
        bound_account(&store, "agy-sess-1").as_deref(),
        Some("murat-agy")
    );

    // Explicit `--account claude-b` on cross-backend resume honors the pinned Claude account.
    let pinned = select(
        &store,
        BackendPreset::Claude,
        Some("claude-b"),
        Some("agy-sess-1"),
        Failover,
        &[],
    )
    .expect("cross-backend pinned resume");
    assert_eq!(
        pinned.account.as_ref().map(|a| a.name.as_str()),
        Some("claude-b")
    );

    // Explicit `--account murat-agy --backend claude` still rejects the family mismatch.
    let wrong_pin = select(
        &store,
        BackendPreset::Claude,
        Some("murat-agy"),
        Some("agy-sess-1"),
        Failover,
        &[],
    );
    assert!(wrong_pin.is_err());

    // Even if the previously bound agy account is disabled, resuming on `--backend claude` works.
    store.set_enabled("murat-agy", false).expect("disable agy");
    let planned = plan_account_launch_with_store(
        &store,
        Failover,
        BackendPreset::Claude,
        None,
        None,
        Some("agy-sess-1"),
        None,
        None,
        "claude-agent-acp".to_string(),
        Vec::new(),
    )
    .await
    .expect("plan cross-backend launch");
    assert_eq!(planned.account.as_deref(), Some("claude-a"));
    assert_eq!(planned.rebound_from.as_deref(), Some("murat-agy"));
    assert!(planned.rebound_cross_backend);

    // If no Claude accounts exist at all, cross-backend resume falls back to host Claude (account=None).
    store.remove("claude-a").expect("rm claude-a");
    store.remove("claude-b").expect("rm claude-b");
    let host_planned = plan_account_launch_with_store(
        &store,
        Failover,
        BackendPreset::Claude,
        None,
        None,
        Some("agy-sess-1"),
        None,
        None,
        "claude-agent-acp".to_string(),
        Vec::new(),
    )
    .await
    .expect("host fallback cross-backend launch");
    assert_eq!(host_planned.account, None);
    assert_eq!(host_planned.rebound_from.as_deref(), Some("murat-agy"));
    assert!(host_planned.rebound_cross_backend);
}

// ---- S11 Slice 0A freeze tests ----

#[test]
fn family_registry_ids_match_serde_clap_and_db_codec_without_collisions() {
    use clap::ValueEnum;

    let families = [Claude, Agy, Chatgpt];
    // Canonical IDs shared with `crates/server/src/db/stores.rs::parse_account_backend`.
    let expected_ids = ["claude", "agy", "chatgpt"];
    assert_eq!(AccountBackend::value_variants(), families.as_slice());

    let mut seen = BTreeSet::new();
    for (backend, expected) in families.into_iter().zip(expected_ids) {
        let label = backend.label();
        assert_eq!(label, expected);
        assert!(!label.is_empty());
        assert!(label.bytes().all(|b| b.is_ascii_lowercase()));
        assert!(seen.insert(label), "duplicate family label `{label}`");

        let serialized = serde_json::to_string(&backend).expect("serialize");
        let unquoted = serialized
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .expect("quoted json string");
        assert_eq!(unquoted, label);
        assert_eq!(
            serde_json::from_str::<AccountBackend>(&serialized).expect("deserialize"),
            backend
        );

        let pv = backend.to_possible_value().expect("clap possible value");
        assert_eq!(pv.get_name(), label);
        assert_eq!(
            AccountBackend::from_str(label, false).expect("clap parse"),
            backend
        );
    }
    assert_eq!(seen.len(), families.len());
}

#[test]
fn named_env_remove_is_complete_and_applied_cross_family() {
    let expected: BTreeSet<&str> = [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_CLOUD_PROJECT",
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "OPENAI_BASE_URL",
        "OPENAI_API_BASE",
        "OPENAI_ORG_ID",
        "OPENAI_ORGANIZATION",
        "OPENAI_PROJECT",
        "OPENAI_PROJECT_ID",
        "OPENAI_ACCESS_TOKEN",
        "CODEX_ACCESS_TOKEN",
        "CODEX_AUTH_TOKEN",
        "AZURE_OPENAI_API_KEY",
        "AZURE_OPENAI_ENDPOINT",
    ]
    .into_iter()
    .collect();
    assert_eq!(NAMED_ENV_REMOVE.len(), 20);
    assert_eq!(expected.len(), 20);
    let actual: BTreeSet<&str> = NAMED_ENV_REMOVE.iter().copied().collect();
    assert_eq!(actual, expected);

    let (dir, store) = temp_store();
    let user_home = dir.path().join("home");
    for (name, backend) in [("c1", Claude), ("a1", Agy), ("o1", Chatgpt)] {
        let acct = enabled(&store, name, backend);
        for mode in [AccountIsolationMode::Dotfiles, AccountIsolationMode::Strict] {
            let plan = build_plan(
                &store,
                Some(&acct),
                Some(&user_home),
                "prog".to_string(),
                Vec::new(),
                true,
                mode,
            )
            .expect("build plan");
            assert_eq!(plan.env_remove.len(), 20, "{name} {mode:?}");
            let removed: BTreeSet<&str> = plan.env_remove.iter().copied().collect();
            assert_eq!(removed, expected, "{name} {mode:?}");
        }
    }
}

#[test]
fn all_families_isolation_plans_preserve_strict_and_dotfiles_invariants() {
    let has_pair = |args: &[String], flag: &str, val: &str| {
        args.windows(2).any(|w| w[0] == flag && w[1] == val)
    };
    let has_triple = |args: &[String], flag: &str, a: &str, b: &str| {
        args.windows(3)
            .any(|w| w[0] == flag && w[1] == a && w[2] == b)
    };
    let has_env = |env: &[(String, String)], key: &str, val: &str| {
        env.iter().any(|(k, v)| k == key && v == val)
    };

    let (dir, store) = temp_store();
    let claude = enabled(&store, "c1", Claude);
    let agy = enabled(&store, "a1", Agy);
    let chatgpt = enabled(&store, "o1", Chatgpt);
    let user_home = dir.path().join("home");
    let root_str = store.root().to_str().expect("utf8").to_string();

    let subjects: [Option<&Account>; 4] = [None, Some(&claude), Some(&agy), Some(&chatgpt)];
    for subject in subjects {
        for mode in [AccountIsolationMode::Dotfiles, AccountIsolationMode::Strict] {
            for bwrap in [false, true] {
                let res = build_plan(
                    &store,
                    subject,
                    Some(&user_home),
                    "prog".to_string(),
                    Vec::new(),
                    bwrap,
                    mode,
                );
                let label = format!("{:?}/{mode:?}/bwrap={bwrap}", subject.map(|a| a.backend));
                let must_fail = matches!(
                    (subject.map(|a| a.backend), mode, bwrap),
                    (_, AccountIsolationMode::Strict, false)
                        | (Some(Agy), AccountIsolationMode::Dotfiles, false)
                );
                if must_fail {
                    assert!(res.is_err(), "expected fail-closed error for {label}");
                    continue;
                }
                let plan = res.unwrap_or_else(|e| panic!("unexpected err for {label}: {e:#}"));
                match (subject, mode) {
                    (None, AccountIsolationMode::Dotfiles) => {
                        assert_eq!(plan.program, "prog", "{label}");
                        assert!(plan.args.is_empty(), "{label}");
                        assert!(plan.env_set.is_empty(), "{label}");
                        assert!(plan.env_remove.is_empty(), "{label}");
                    }
                    (None, AccountIsolationMode::Strict) => {
                        assert_eq!(plan.program, "bwrap", "{label}");
                        assert!(has_pair(&plan.args, "--tmpfs", &root_str), "{label}");
                        assert!(plan.env_set.is_empty(), "{label}");
                        assert!(plan.env_remove.is_empty(), "{label}");
                    }
                    (Some(acct), AccountIsolationMode::Dotfiles) => {
                        assert_eq!(plan.env_remove, NAMED_ENV_REMOVE, "{label}");
                        assert!(has_env(&plan.env_set, "MH_ACCOUNT", &acct.name), "{label}");
                        let home = store.home(&acct.name);
                        let home_str = home.to_str().expect("utf8");
                        match acct.backend {
                            Claude => {
                                assert_eq!(plan.program, "prog", "{label}");
                                assert!(
                                    has_env(&plan.env_set, "CLAUDE_CONFIG_DIR", home_str),
                                    "{label}"
                                );
                            }
                            Chatgpt => {
                                let codex = home.join("codex");
                                let codex_str = codex.to_str().expect("utf8");
                                assert_eq!(plan.program, "prog", "{label}");
                                assert!(has_env(&plan.env_set, "CODEX_HOME", codex_str), "{label}");
                            }
                            Agy => {
                                let gemini = user_home.join(".gemini");
                                let gemini_str = gemini.to_str().expect("utf8");
                                assert_eq!(plan.program, "bwrap", "{label}");
                                assert!(!has_pair(&plan.args, "--tmpfs", &root_str), "{label}");
                                assert!(
                                    has_triple(&plan.args, "--bind", home_str, gemini_str),
                                    "{label}"
                                );
                            }
                        }
                    }
                    (Some(acct), AccountIsolationMode::Strict) => {
                        assert_eq!(plan.program, "bwrap", "{label}");
                        assert_eq!(plan.env_remove, NAMED_ENV_REMOVE, "{label}");
                        assert!(has_pair(&plan.args, "--tmpfs", &root_str), "{label}");
                        assert!(has_env(&plan.env_set, "MH_ACCOUNT", &acct.name), "{label}");
                        let home = store.home(&acct.name);
                        let home_str = home.to_str().expect("utf8");
                        match acct.backend {
                            Claude => {
                                let user_claude = user_home.join(".claude");
                                let user_claude_str = user_claude.to_str().expect("utf8");
                                assert!(
                                    has_triple(&plan.args, "--bind", home_str, home_str),
                                    "{label}"
                                );
                                assert!(
                                    has_pair(&plan.args, "--tmpfs", user_claude_str),
                                    "{label}"
                                );
                                assert!(
                                    has_env(&plan.env_set, "CLAUDE_CONFIG_DIR", home_str),
                                    "{label}"
                                );
                            }
                            Agy => {
                                let gemini = user_home.join(".gemini");
                                let gemini_str = gemini.to_str().expect("utf8");
                                assert!(
                                    has_triple(&plan.args, "--bind", home_str, gemini_str),
                                    "{label}"
                                );
                            }
                            Chatgpt => {
                                let codex = home.join("codex");
                                let codex_str = codex.to_str().expect("utf8");
                                let user_codex = user_home.join(".codex");
                                let user_codex_str = user_codex.to_str().expect("utf8");
                                assert!(
                                    has_triple(&plan.args, "--bind", codex_str, codex_str),
                                    "{label}"
                                );
                                assert!(has_pair(&plan.args, "--tmpfs", user_codex_str), "{label}");
                                assert!(has_env(&plan.env_set, "CODEX_HOME", codex_str), "{label}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for acct in [&claude, &agy, &chatgpt] {
            let home = store.home(&acct.name);
            fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).expect("chmod 755");
            for mode in [AccountIsolationMode::Dotfiles, AccountIsolationMode::Strict] {
                assert!(
                    build_plan(
                        &store,
                        Some(acct),
                        Some(&user_home),
                        "prog".to_string(),
                        Vec::new(),
                        true,
                        mode,
                    )
                    .is_err(),
                    "expected mode check error for {} in {mode:?}",
                    acct.name
                );
            }
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).expect("chmod 700");
        }
        let codex_home = store.home(&chatgpt.name).join("codex");
        fs::set_permissions(&codex_home, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        for mode in [AccountIsolationMode::Dotfiles, AccountIsolationMode::Strict] {
            assert!(
                build_plan(
                    &store,
                    Some(&chatgpt),
                    Some(&user_home),
                    "prog".to_string(),
                    Vec::new(),
                    true,
                    mode,
                )
                .is_err(),
                "expected codex subdir mode check error in {mode:?}"
            );
        }
        fs::set_permissions(&codex_home, fs::Permissions::from_mode(0o700)).expect("chmod 700");
    }
}

#[test]
fn status_and_quota_errors_never_leak_tokens_or_raw_pii() {
    use harness_core::error::SkipReason;

    let secrets = [
        "sk-ant-api03-SECRET1234567890",
        "Bearer eyJSECRETTOKEN",
        "eyJSECRETTOKEN",
        "user@example.com",
        "org_SECRET_99",
    ];
    let assert_clean = |text: &str, ctx: &str| {
        for s in secrets {
            assert!(!text.contains(s), "leaked `{s}` in {ctx}: {text}");
        }
    };

    let status_cases = [
        (
            true,
            "Logged in using ChatGPT\nBearer eyJSECRETTOKEN user@example.com org_SECRET_99",
            true,
            "Logged in using ChatGPT",
        ),
        (
            false,
            "Logged in using ChatGPT\nBearer eyJSECRETTOKEN user@example.com",
            false,
            "codex login status failed",
        ),
        (
            true,
            "Not logged in\nsk-ant-api03-SECRET1234567890 user@example.com",
            false,
            "not logged in",
        ),
        (
            false,
            "Not logged in\nsk-ant-api03-SECRET1234567890",
            false,
            "not logged in",
        ),
        (
            true,
            "Logged in using sk-ant-api03-SECRET1234567890",
            false,
            "not logged in using ChatGPT",
        ),
        (
            true,
            "sk-ant-api03-SECRET1234567890 Bearer eyJSECRETTOKEN user@example.com org_SECRET_99",
            false,
            "unexpected codex login status",
        ),
        (
            false,
            "sk-ant-api03-SECRET1234567890 Bearer eyJSECRETTOKEN user@example.com org_SECRET_99",
            false,
            "codex login status failed",
        ),
    ];
    for (success, raw, exp_logged_in, exp_detail) in status_cases {
        let rep = chatgpt_status(success, raw);
        assert_eq!(rep.logged_in, exp_logged_in, "raw={raw:?}");
        assert_eq!(rep.detail, exp_detail, "raw={raw:?}");
        assert_clean(&rep.detail, "chatgpt_status");
    }

    let claude_json_ok = r#"{
        "loggedIn": true,
        "email": "user@example.com",
        "orgId": "org_SECRET_99",
        "token": "sk-ant-api03-SECRET1234567890",
        "auth": "Bearer eyJSECRETTOKEN",
        "loginExpiresAt": "2027-01-08T05:13:30.941Z"
    }"#;
    let claude_json_out = r#"{
        "loggedIn": false,
        "email": "user@example.com",
        "orgId": "org_SECRET_99",
        "token": "sk-ant-api03-SECRET1234567890",
        "auth": "Bearer eyJSECRETTOKEN"
    }"#;
    let raw_secret =
        "sk-ant-api03-SECRET1234567890 Bearer eyJSECRETTOKEN user@example.com org_SECRET_99";
    let classify_cases = [
        (Claude, true, claude_json_ok, (true, Some(1_799_385_210))),
        (Claude, true, claude_json_out, (false, None)),
        (Claude, true, raw_secret, (true, None)),
        (Claude, false, raw_secret, (false, None)),
        (Agy, true, raw_secret, (true, None)),
        (Agy, false, raw_secret, (false, None)),
        (Chatgpt, true, raw_secret, (true, None)),
        (Chatgpt, false, raw_secret, (false, None)),
    ];
    for (backend, success, input, expected) in classify_cases {
        let got = classify_check(backend, success, input);
        assert_eq!(got, expected, "{backend:?}/{success}");
        assert_clean(&format!("{got:?}"), "classify_check");
    }

    let failures = [
        FetchFailure::Unauthorized,
        FetchFailure::RateLimited {
            retry_after_secs: None,
        },
        FetchFailure::RateLimited {
            retry_after_secs: Some(60),
        },
        FetchFailure::Timeout,
        FetchFailure::Network,
        FetchFailure::Http(500),
        FetchFailure::Parse,
    ];
    for failure in failures {
        let expected_code = match failure {
            FetchFailure::Unauthorized => "unauthorized".to_string(),
            FetchFailure::RateLimited { .. } => "rate_limited".to_string(),
            FetchFailure::Timeout => "timeout".to_string(),
            FetchFailure::Network => "network".to_string(),
            FetchFailure::Http(code) => format!("http_{code}"),
            FetchFailure::Parse => "parse".to_string(),
        };
        let (empty, unavail_note) = quota_view(FetchOutcome::Unavailable(failure));
        assert!(empty.is_empty());
        let unavail_note = unavail_note.expect("unavailable note");
        assert_eq!(unavail_note, format!("unavailable ({expected_code})"));
        assert_clean(&unavail_note, "quota_view unavailable");

        let cached = vec![qb("5h", Some(42.0))];
        let (stale_buckets, stale_note) = quota_view(FetchOutcome::Stale {
            value: cached.clone(),
            age_secs: 600,
            why: failure,
        });
        assert_eq!(stale_buckets, cached);
        let stale_note = stale_note.expect("stale note");
        assert_eq!(stale_note, format!("stale (10m · {expected_code})"));
        assert_clean(&stale_note, "quota_view stale");
    }

    let (nc_buckets, nc_note) = quota_view(FetchOutcome::Skipped(SkipReason::NoCredentials));
    assert!(nc_buckets.is_empty());
    assert_eq!(
        nc_note.as_deref(),
        Some("quota unavailable: no_credentials")
    );
    assert_eq!(
        quota_view(FetchOutcome::Skipped(SkipReason::Test)),
        (Vec::new(), None)
    );
    assert_eq!(
        quota_view(FetchOutcome::Skipped(SkipReason::Disabled)),
        (Vec::new(), None)
    );
}

#[tokio::test]
async fn usage_report_is_hermetic_under_cfg_test_for_all_families() {
    let (_dir, store) = temp_store();
    enabled(&store, "claude-creds", Claude);
    let creds_path = store.home("claude-creds").join(".credentials.json");
    fs::write(
        &creds_path,
        r#"{"claudeAiOauth":{"accessToken":"dummy-not-a-real-token"}}"#,
    )
    .expect("write synthetic credentials");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&creds_path, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    }
    enabled(&store, "claude-no-creds", Claude);
    enabled(&store, "oai", Chatgpt);
    enabled(&store, "agy-acct", Agy);

    let report = usage_report(&store, None).await.expect("usage report");
    assert_eq!(report.len(), 4);

    assert_eq!(report[0].name, "claude-creds");
    assert_eq!(report[0].backend, Claude);
    assert!(report[0].quotas.is_empty());
    assert_eq!(report[0].native, None);
    assert_eq!(report[0].quota_note, None);
    assert!(!format!("{:?}", report[0]).contains("dummy-not-a-real-token"));

    assert_eq!(report[1].name, "claude-no-creds");
    assert_eq!(report[1].backend, Claude);
    assert!(report[1].quotas.is_empty());
    assert_eq!(report[1].native, None);
    assert_eq!(
        report[1].quota_note.as_deref(),
        Some("quota unavailable: no_credentials")
    );

    assert_eq!(report[2].name, "oai");
    assert_eq!(report[2].backend, Chatgpt);
    assert!(report[2].quotas.is_empty());
    assert_eq!(report[2].native, None);
    assert_eq!(report[2].quota_note, None);

    assert_eq!(report[3].name, "agy-acct");
    assert_eq!(report[3].backend, Agy);
    assert!(report[3].quotas.is_empty());
    assert_eq!(report[3].native, None);
    assert_eq!(report[3].quota_note, None);
}

#[test]
fn agy_unavailable_native_redacts_secrets() {
    let err = anyhow::anyhow!("auth failed: Bearer eyJSECRETTOKEN")
        .context("mht_0123456789abcdef rejected");
    let native = format_agy_unavailable_native(&err);
    assert!(native.starts_with("unavailable: "), "{native}");
    assert!(!native.contains("mht_0123456789abcdef"), "{native}");
    assert!(!native.contains("eyJSECRETTOKEN"), "{native}");
    assert!(native.contains("[REDACTED]"), "{native}");
}

#[test]
fn agy_dual_quota_groups_isolated_in_exhausted_cooldown_and_labels() {
    use super::router::active_cooldown_for_model;
    use super::usage::note_failure_for_model;
    use super::weight::quota_bucket_label;

    assert_eq!(quota_bucket_label(Agy, Some("gemini")), "agy/gemini");
    assert_eq!(
        quota_bucket_label(Agy, Some("gemini-4-hydrogen")),
        "agy/gemini"
    );
    assert_eq!(quota_bucket_label(Agy, Some("sonnet")), "agy/claude/gpt");
    assert_eq!(quota_bucket_label(Agy, None), "agy/claude/gpt");
    assert_eq!(quota_bucket_label(Claude, Some("gemini")), "claude");
    assert_eq!(quota_bucket_label(Chatgpt, Some("sonnet")), "chatgpt");

    let (_dir, store) = temp_store();
    let agy = enabled(&store, "agy-dual", Agy);

    // Exhausted-account isolation between Gemini and Claude/GPT groups.
    seed_quota(
        &store,
        "agy-dual",
        NOW,
        vec![qb("Gemini 5h", Some(0.0)), qb("Claude/GPT 5h", Some(80.0))],
    );
    assert!(exhausted_accounts(&store, NOW, Some("gemini")).contains("agy-dual"));
    assert!(!exhausted_accounts(&store, NOW, Some("sonnet")).contains("agy-dual"));
    assert!(exhausted_accounts(&store, NOW, None).contains("agy-dual"));

    seed_quota(
        &store,
        "agy-dual",
        NOW,
        vec![qb("Gemini 5h", Some(80.0)), qb("Claude/GPT 5h", Some(0.0))],
    );
    assert!(!exhausted_accounts(&store, NOW, Some("gemini")).contains("agy-dual"));
    assert!(exhausted_accounts(&store, NOW, Some("sonnet")).contains("agy-dual"));
    assert!(exhausted_accounts(&store, NOW, None).contains("agy-dual"));

    seed_quota(
        &store,
        "agy-dual",
        NOW,
        vec![qb("Gemini 5h", Some(80.0)), qb("Claude/GPT 5h", Some(80.0))],
    );
    assert!(!exhausted_accounts(&store, NOW, Some("gemini")).contains("agy-dual"));
    assert!(!exhausted_accounts(&store, NOW, Some("sonnet")).contains("agy-dual"));
    assert!(!exhausted_accounts(&store, NOW, None).contains("agy-dual"));

    // Per-group cooldown isolation: cooling one group leaves the other group and `None` usable.
    note_failure_for_model(
        &store,
        "agy-dual",
        Some("gemini-4-hydrogen"),
        "quota reached; Resets in 30m",
    );
    let check_at = now_secs();
    let state: super::State = store.load(super::STATE_FILE).expect("load state");
    assert!(!state.cooldowns.contains_key("agy-dual"));
    assert!(state.model_cooldowns.contains_key("agy-dual:gemini"));
    assert!(!state.model_cooldowns.contains_key("agy-dual:claude/gpt"));
    assert!(active_cooldown_for_model(&agy, &state, check_at, Some("gemini")).is_some());
    assert!(active_cooldown_for_model(&agy, &state, check_at, Some("sonnet")).is_none());
    assert!(active_cooldown_for_model(&agy, &state, check_at, None).is_none());

    // Cooling both groups sets distinct expiries; `None` reports the earlier expiry.
    note_failure_for_model(
        &store,
        "agy-dual",
        Some("sonnet"),
        "quota reached; Resets in 60m",
    );
    let state: super::State = store.load(super::STATE_FILE).expect("load state");
    let gem_cd =
        active_cooldown_for_model(&agy, &state, check_at, Some("gemini")).expect("gemini cooldown");
    let cg_cd = active_cooldown_for_model(&agy, &state, check_at, Some("sonnet"))
        .expect("claude/gpt cooldown");
    let none_cd =
        active_cooldown_for_model(&agy, &state, check_at, None).expect("both groups cooling");
    assert!(cg_cd > gem_cd);
    assert_eq!(none_cd, gem_cd.min(cg_cd));
}

// ---- Bug 009 tests ----

#[test]
fn bug009_capacity_factor_ordering_between_small_and_big_groups() {
    let (_dir, store) = temp_store();
    enabled(&store, "agy-1", Agy);
    enabled(&store, "claude-1", Claude);
    enabled(&store, "chatgpt-1", Chatgpt);

    seed_quota(
        &store,
        "agy-1",
        NOW,
        vec![
            qb("Gemini 5h", Some(100.0)),
            qb("Gemini 7d", Some(100.0)),
            qb("Claude/GPT 5h", Some(100.0)),
            qb("Claude/GPT 7d", Some(100.0)),
        ],
    );
    seed_quota(&store, "claude-1", NOW, claude_buckets(100.0, 100.0));
    seed_quota(&store, "chatgpt-1", NOW, claude_buckets(100.0, 100.0));

    let tuning = CacheRobinTuning::default();
    let agy_sonnet =
        evaluate_account_candidate_in_store(Some(&store), Agy, Some("sonnet"), None, NOW, &tuning);
    let agy_gemini = evaluate_account_candidate_in_store(
        Some(&store),
        Agy,
        Some("gemini-4-hydrogen"),
        None,
        NOW,
        &tuning,
    );
    let claude = evaluate_account_candidate_in_store(
        Some(&store),
        Claude,
        Some("sonnet"),
        None,
        NOW,
        &tuning,
    );
    let chatgpt = evaluate_account_candidate_in_store(
        Some(&store),
        Chatgpt,
        Some("gpt-6.2-sol"),
        None,
        NOW,
        &tuning,
    );

    assert_close(agy_sonnet.score, 0.25);
    assert_close(agy_gemini.score, 1.0);
    assert_close(claude.score, 1.0);
    assert_close(chatgpt.score, 1.0);
    assert!(agy_sonnet.score < agy_gemini.score);
    assert!(agy_sonnet.score < claude.score);
    assert!(agy_sonnet.score < chatgpt.score);

    seed_quota(
        &store,
        "agy-1",
        NOW,
        vec![
            qb("Gemini 5h", Some(60.0)),
            qb("Gemini 7d", Some(100.0)),
            qb("Claude/GPT 5h", Some(100.0)),
            qb("Claude/GPT 7d", Some(100.0)),
        ],
    );

    let agy_gemini = evaluate_account_candidate_in_store(
        Some(&store),
        Agy,
        Some("gemini-4-hydrogen"),
        None,
        NOW,
        &tuning,
    );
    let agy_sonnet =
        evaluate_account_candidate_in_store(Some(&store), Agy, Some("sonnet"), None, NOW, &tuning);

    assert_close(agy_gemini.score, 0.60);
    assert_close(agy_sonnet.score, 0.25);
    assert!(agy_gemini.score > agy_sonnet.score);
    assert_eq!(agy_gemini.best_account.as_deref(), Some("agy-1"));
    assert_eq!(agy_gemini.best_q5h, Some(60.0));
    assert_eq!(agy_gemini.best_q7d, Some(100.0));
    assert_eq!(agy_sonnet.best_account.as_deref(), Some("agy-1"));
    assert_eq!(agy_sonnet.best_q5h, Some(100.0));
    assert_eq!(agy_sonnet.best_q7d, Some(100.0));
}

#[test]
fn bug009_zero_pct_account_never_picked_while_healthy_exists_and_agy_groups_isolated() {
    let (_dir, store) = temp_store();
    enabled(&store, "exhausted-agy", Agy);
    enabled(&store, "healthy-agy", Agy);

    seed_quota(
        &store,
        "exhausted-agy",
        NOW,
        vec![
            QuotaBucket {
                label: "Claude/GPT 5h".to_string(),
                remaining_pct: Some(0.0),
                resets_at: Some("Resets in 3h27m".to_string()),
                disabled: false,
                detail: None,
            },
            qb("Gemini 5h", Some(85.0)),
            qb("Gemini 7d", Some(75.0)),
        ],
    );
    seed_quota(
        &store,
        "healthy-agy",
        NOW,
        vec![
            qb("Claude/GPT 5h", Some(97.0)),
            qb("Claude/GPT 7d", Some(90.0)),
            qb("Gemini 5h", Some(0.0)),
        ],
    );

    let tuning = CacheRobinTuning::default();
    let check_now = NOW + QUOTA_MAX_AGE_SECS + 60;

    let exhausted_sonnet = exhausted_accounts(&store, check_now, Some("sonnet"));
    assert!(exhausted_sonnet.contains("exhausted-agy"));
    assert!(!exhausted_sonnet.contains("healthy-agy"));

    let sonnet_eval = evaluate_account_candidate_in_store(
        Some(&store),
        Agy,
        Some("sonnet"),
        None,
        check_now,
        &tuning,
    );
    assert_eq!(sonnet_eval.best_account.as_deref(), Some("healthy-agy"));

    let sonnet_hint = AffinityHint {
        cwd: None,
        model: Some("sonnet".to_string()),
        parent_account: None,
    };
    let sonnet_pick = select_at(
        &store,
        BackendPreset::Agy,
        None,
        None,
        CacheRobin,
        &[],
        Some(&sonnet_hint),
        check_now,
        tuning,
    )
    .expect("select sonnet")
    .account
    .expect("sonnet account")
    .name;
    assert_eq!(sonnet_pick, "healthy-agy");

    let gemini_eval = evaluate_account_candidate_in_store(
        Some(&store),
        Agy,
        Some("gemini-4-hydrogen"),
        None,
        NOW,
        &tuning,
    );
    assert_eq!(gemini_eval.best_account.as_deref(), Some("exhausted-agy"));
    assert_eq!(gemini_eval.best_q5h, Some(85.0));
    assert_eq!(gemini_eval.best_q7d, Some(75.0));

    let gemini_hint = AffinityHint {
        cwd: None,
        model: Some("gemini-4-hydrogen".to_string()),
        parent_account: None,
    };
    let gemini_pick = select_at(
        &store,
        BackendPreset::Agy,
        None,
        None,
        CacheRobin,
        &[],
        Some(&gemini_hint),
        NOW,
        tuning,
    )
    .expect("select gemini")
    .account
    .expect("gemini account")
    .name;
    assert_eq!(gemini_pick, "exhausted-agy");
}

#[tokio::test]
async fn bug009_session_exhausted_group_and_failover_switch_account() {
    use super::router::with_excluded_accounts;
    use super::usage::mark_session_quota_group_exhausted;

    let (dir, store) = temp_store();
    enabled(&store, "acct-a", Agy);
    enabled(&store, "acct-b", Agy);
    let both_90 = vec![
        qb("Gemini 5h", Some(90.0)),
        qb("Gemini 7d", Some(90.0)),
        qb("Claude/GPT 5h", Some(90.0)),
        qb("Claude/GPT 7d", Some(90.0)),
    ];
    seed_quota(&store, "acct-a", NOW, both_90.clone());
    seed_quota(&store, "acct-b", NOW, both_90);

    mark_session_quota_group_exhausted(&store, "acct-a", Agy, Some("sonnet"), Some(NOW + 1800));

    let exhausted_sonnet = exhausted_accounts(&store, NOW, Some("sonnet"));
    assert!(exhausted_sonnet.contains("acct-a"));
    assert!(!exhausted_sonnet.contains("acct-b"));
    assert!(!exhausted_accounts(&store, NOW, Some("gemini-4-hydrogen")).contains("acct-a"));

    let tuning = CacheRobinTuning::default();
    let sonnet_eval =
        evaluate_account_candidate_in_store(Some(&store), Agy, Some("sonnet"), None, NOW, &tuning);
    assert_eq!(sonnet_eval.best_account.as_deref(), Some("acct-b"));

    let sonnet_hint = AffinityHint {
        cwd: None,
        model: Some("sonnet".to_string()),
        parent_account: None,
    };
    let sonnet_pick = select_at(
        &store,
        BackendPreset::Agy,
        None,
        None,
        CacheRobin,
        &[],
        Some(&sonnet_hint),
        NOW,
        tuning,
    )
    .expect("select sonnet")
    .account
    .expect("sonnet account")
    .name;
    assert_eq!(sonnet_pick, "acct-b");

    let gemini_hint = AffinityHint {
        cwd: None,
        model: Some("gemini-4-hydrogen".to_string()),
        parent_account: None,
    };
    let excluded = vec!["acct-a".to_string()];
    let gemini_pick = select_at(
        &store,
        BackendPreset::Agy,
        None,
        None,
        CacheRobin,
        &excluded,
        Some(&gemini_hint),
        NOW,
        tuning,
    )
    .expect("select gemini excluding acct-a")
    .account
    .expect("gemini account")
    .name;
    assert_eq!(gemini_pick, "acct-b");

    // Verify `with_excluded_accounts` is honored by `plan_account_launch_with_store`
    // using Claude (no `bwrap` required in dotfiles mode).
    enabled(&store, "claude-a", Claude);
    enabled(&store, "claude-b", Claude);
    let now = now_secs();
    seed_quota(&store, "claude-a", now, claude_buckets(90.0, 90.0));
    seed_quota(&store, "claude-b", now, claude_buckets(90.0, 90.0));
    let proj = dir.path().join("proj");
    fs::create_dir_all(&proj).expect("mkdir");

    let first_plan = plan_account_launch_with_store(
        &store,
        CacheRobin,
        BackendPreset::Claude,
        Some("sonnet"),
        None,
        None,
        Some(&proj),
        None,
        "claude".to_string(),
        vec!["acp".to_string()],
    )
    .await
    .expect("initial claude plan");
    let first_acct = first_plan.account.clone().expect("initial claude account");
    assert!(
        first_acct == "claude-a" || first_acct == "claude-b",
        "{first_acct}"
    );
    drop(first_plan);

    let failover_plan = with_excluded_accounts(
        vec![first_acct.clone()],
        plan_account_launch_with_store(
            &store,
            CacheRobin,
            BackendPreset::Claude,
            Some("sonnet"),
            None,
            None,
            Some(&proj),
            None,
            "claude".to_string(),
            vec!["acp".to_string()],
        ),
    )
    .await
    .expect("failover claude plan");
    let failover_acct = failover_plan
        .account
        .clone()
        .expect("failover claude account");
    assert!(
        failover_acct == "claude-a" || failover_acct == "claude-b",
        "{failover_acct}"
    );
    assert_ne!(failover_acct, first_acct);
}

#[test]
fn session_exhausted_entries_expire_and_default_to_ttl() {
    use super::usage::{
        SESSION_EXHAUSTED_DEFAULT_TTL_SECS, mark_session_quota_group_exhausted,
        parse_reset_time_now,
    };

    let (_dir, store) = temp_store();
    enabled(&store, "past-acct", Agy);
    enabled(&store, "boundary-acct", Agy);
    enabled(&store, "future-acct", Agy);
    enabled(&store, "ttl-acct", Agy);

    // Past and boundary expiries are ignored (and lazily removed).
    mark_session_quota_group_exhausted(&store, "past-acct", Agy, Some("sonnet"), Some(NOW - 1));
    mark_session_quota_group_exhausted(&store, "boundary-acct", Agy, Some("sonnet"), Some(NOW));
    // Future expiry is treated as exhausted for its quota group until reset.
    mark_session_quota_group_exhausted(&store, "future-acct", Agy, Some("sonnet"), Some(NOW + 600));

    let at_now = exhausted_accounts(&store, NOW, Some("sonnet"));
    assert!(!at_now.contains("past-acct"));
    assert!(!at_now.contains("boundary-acct"));
    assert!(at_now.contains("future-acct"));
    assert!(!exhausted_accounts(&store, NOW, Some("gemini-4-hydrogen")).contains("future-acct"));

    // Once past expiry, `future-acct` is no longer exhausted and is lazily evicted.
    assert!(!exhausted_accounts(&store, NOW + 600, Some("sonnet")).contains("future-acct"));
    assert!(!exhausted_accounts(&store, NOW, Some("sonnet")).contains("future-acct"));

    // Passing `None` falls back to `SESSION_EXHAUSTED_DEFAULT_TTL_SECS` from now.
    let before = now_secs();
    mark_session_quota_group_exhausted(&store, "ttl-acct", Agy, Some("sonnet"), None);
    let after = now_secs();
    let active_ttl = before + SESSION_EXHAUSTED_DEFAULT_TTL_SECS - 1;
    let expired_ttl = after + SESSION_EXHAUSTED_DEFAULT_TTL_SECS;
    assert!(exhausted_accounts(&store, active_ttl, Some("sonnet")).contains("ttl-acct"));
    assert!(!exhausted_accounts(&store, expired_ttl, Some("sonnet")).contains("ttl-acct"));

    // `parse_reset_time_now` extracts relative reset durations from provider warnings.
    let parse_before = now_secs();
    let parsed = parse_reset_time_now("Resets in 2h.").expect("relative reset time");
    let parse_after = now_secs();
    assert!(parsed >= parse_before + 2 * 3600);
    assert!(parsed <= parse_after + 2 * 3600);
    assert_eq!(parse_reset_time_now("Quota reached."), None);
}
