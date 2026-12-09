use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use tempfile::TempDir;

use super::AccountBackend::{Agy, Claude};
use super::isolation::build_plan;
use super::router::AccountStrategy::{Failover, LeastLoaded, RoundRobin};
use super::router::{FamilyHealth, bind_session, family_health, select};
use super::usage::{
    AccountUsage, QuotaBucket, UsageWindow, format_account_usage_text, format_quota_bar,
    format_reset_in, is_quota_error, note_failure, parse_agy_usage_tsv,
    parse_claude_oauth_usage_json, parse_reset_time, record_at, usage_report, windows_at,
};
use super::{Account, AccountBackend, AccountStore, now_secs, validate_name};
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
