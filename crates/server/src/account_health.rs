//! Periodic background account health monitor with Telegram Admin alerts and audit events.
//!
//! Runs zero-LLM-token probes ([`probe_account_health`]) on a configurable interval and reports
//! login drops, recoveries, and upcoming Claude login expiries without ever mutating accounts or
//! logging secrets/raw CLI details.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use harness_agent::accounts::{AccountBackend, AccountHealth, AccountStore, probe_account_health};
use harness_core::fleet::redact::redact_secrets;
use serde_json::json;

use crate::fleet::audit::{AuditActor, AuditLog};
use crate::fleet::store_util::now_unix;
use crate::knowledge::store::format_utc_date;
use crate::telegram::TelegramHub;

/// Default interval between periodic account health probes (1 hour; `0` disables).
pub const DEFAULT_ACCOUNT_HEALTH_INTERVAL_SECS: u64 = 3600;
/// Delay after server startup before the first health probe runs (2 minutes).
pub const FIRST_PROBE_DELAY_SECS: u64 = 2 * 60;
const SECS_PER_DAY: u64 = 86_400;
const EXPIRY_WARN_WINDOW_SECS: u64 = 7 * SECS_PER_DAY;
/// Delay before re-probing accounts that looked logged out.
const LOGGED_OUT_RECHECK_DELAY: Duration = Duration::from_secs(60);

/// Folds a confirmation probe into the first one: an account counts as logged in when either
/// probe saw it logged in (the later probe's expiry wins when present).
fn merge_recheck(first: &mut [AccountHealth], second: &[AccountHealth]) {
    for probe in first.iter_mut().filter(|p| !p.logged_in) {
        if let Some(again) = second.iter().find(|s| s.name == probe.name)
            && again.logged_in
        {
            probe.logged_in = true;
            probe.login_expires_at = again.login_expires_at.or(probe.login_expires_at);
        }
    }
}

/// Last observed health state for one account (in-memory only).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountHealthRecord {
    pub last_logged_in: Option<bool>,
    /// UTC calendar day (`unix_secs / 86_400`) of the last expiry warning.
    pub last_expiry_warn_day: Option<u64>,
}

/// In-memory per-account state tracked across probes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthMonitorState {
    pub accounts: BTreeMap<String, AccountHealthRecord>,
}

/// Deduplicated health event emitted by [`evaluate_probes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthAlert {
    LoggedOut {
        account: String,
        backend: AccountBackend,
    },
    Recovered {
        account: String,
        backend: AccountBackend,
    },
    LoginExpiring {
        account: String,
        backend: AccountBackend,
        expires_at: u64,
        days_remaining: u64,
    },
}

/// Evaluates `probes` against `state` at `now_secs`, updating `state` and returning any alerts
/// to emit.
///
/// - Emits [`HealthAlert::LoggedOut`] on the first observation if logged out, or on any
///   `logged_in: true -> false` transition.
/// - Emits [`HealthAlert::Recovered`] on `logged_in: false -> true`.
/// - Emits [`HealthAlert::LoginExpiring`] when a logged-in Claude account expires within 7 days,
///   at most once per UTC calendar day per account.
pub fn evaluate_probes(
    state: &mut HealthMonitorState,
    probes: &[AccountHealth],
    now_secs: u64,
) -> Vec<HealthAlert> {
    let today_day = now_secs / SECS_PER_DAY;
    let mut alerts = Vec::new();
    for probe in probes {
        let entry = state.accounts.entry(probe.name.clone()).or_default();
        match (entry.last_logged_in, probe.logged_in) {
            (None | Some(true), false) => {
                alerts.push(HealthAlert::LoggedOut {
                    account: probe.name.clone(),
                    backend: probe.backend,
                });
            }
            (Some(false), true) => {
                alerts.push(HealthAlert::Recovered {
                    account: probe.name.clone(),
                    backend: probe.backend,
                });
            }
            (None | Some(true), true) | (Some(false), false) => {}
        }
        entry.last_logged_in = Some(probe.logged_in);

        if probe.logged_in
            && probe.backend == AccountBackend::Claude
            && let Some(expires_at) = probe.login_expires_at
            && expires_at.saturating_sub(now_secs) <= EXPIRY_WARN_WINDOW_SECS
            && entry.last_expiry_warn_day != Some(today_day)
        {
            let expires_day = expires_at / SECS_PER_DAY;
            let days_remaining = expires_day.saturating_sub(today_day);
            entry.last_expiry_warn_day = Some(today_day);
            alerts.push(HealthAlert::LoginExpiring {
                account: probe.name.clone(),
                backend: probe.backend,
                expires_at,
                days_remaining,
            });
        }
    }
    alerts
}

/// Formats an alert for Telegram Admin notification (contains only account name, backend and dates).
pub fn format_alert_text(alert: &HealthAlert) -> String {
    let raw = match alert {
        HealthAlert::LoggedOut { account, backend } => format!(
            "⚠️ Hesap oturumu düştü: {account} ({}). Yeniden giriş: `mini_harness account cli {account}` (host üzerinde).",
            backend.label()
        ),
        HealthAlert::Recovered { account, backend } => {
            format!(
                "✅ Hesap oturumu geri geldi: {account} ({}).",
                backend.label()
            )
        }
        HealthAlert::LoginExpiring {
            account,
            backend: _,
            expires_at,
            days_remaining,
        } => {
            let date = format_utc_date(*expires_at);
            format!(
                "⏳ {account} (claude) girişi {date} tarihinde sona eriyor ({days_remaining} gün). `mini_harness account cli {account}` ile yenile."
            )
        }
    };
    redact_secrets(&raw)
}

fn record_alert_audit(alert: &HealthAlert, audit: &AuditLog) {
    match alert {
        HealthAlert::LoggedOut { account, backend } => {
            eprintln!(
                "[account_health] logged_out account={} backend={}",
                account,
                backend.label()
            );
            audit.ok(
                "account.health.logged_out",
                AuditActor::system(),
                Some(account.clone()),
                json!({
                    "account": account,
                    "backend": backend.label(),
                }),
            );
        }
        HealthAlert::Recovered { account, backend } => {
            eprintln!(
                "[account_health] recovered account={} backend={}",
                account,
                backend.label()
            );
            audit.ok(
                "account.health.recovered",
                AuditActor::system(),
                Some(account.clone()),
                json!({
                    "account": account,
                    "backend": backend.label(),
                }),
            );
        }
        HealthAlert::LoginExpiring {
            account,
            backend,
            expires_at,
            days_remaining,
        } => {
            eprintln!(
                "[account_health] login_expiring account={} backend={} expires_at={} days={}",
                account,
                backend.label(),
                expires_at,
                days_remaining
            );
            audit.ok(
                "account.health.login_expiring",
                AuditActor::system(),
                Some(account.clone()),
                json!({
                    "account": account,
                    "backend": backend.label(),
                    "expires_at": expires_at,
                }),
            );
        }
    }
}

async fn dispatch_alerts(alerts: &[HealthAlert], tg_hub: Option<&TelegramHub>, audit: &AuditLog) {
    for alert in alerts {
        record_alert_audit(alert, audit);
        if let Some(tg) = tg_hub {
            let text = format_alert_text(alert);
            if let Err(err) = tg.notify_text(None, &text, true).await {
                eprintln!(
                    "[account_health] Telegram notice failed: {}",
                    redact_secrets(&err)
                );
            }
        }
    }
}

/// Runs the periodic account health monitor forever. First probe runs 2 minutes after startup,
/// then every `interval`. Returns immediately when `interval` is zero or under `cfg!(test)`.
pub async fn run_monitor(
    store: AccountStore,
    interval: Duration,
    tg_hub: Option<Arc<TelegramHub>>,
    audit: Arc<AuditLog>,
) {
    if interval.is_zero() || cfg!(test) {
        return;
    }
    let first = tokio::time::Instant::now() + Duration::from_secs(FIRST_PROBE_DELAY_SECS);
    let mut tick = tokio::time::interval_at(first, interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut state = HealthMonitorState::default();
    loop {
        tick.tick().await;
        let mut probes = probe_account_health(&store).await;
        if probes.iter().any(|p| !p.logged_in) {
            // A single failed probe is often transient (network blip, slow CLI start): confirm
            // with a second probe a minute later and only treat accounts failing both as down.
            tokio::time::sleep(LOGGED_OUT_RECHECK_DELAY).await;
            let second = probe_account_health(&store).await;
            merge_recheck(&mut probes, &second);
        }
        let alerts = evaluate_probes(&mut state, &probes, now_unix());
        if !alerts.is_empty() {
            dispatch_alerts(&alerts, tg_hub.as_deref(), &audit).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::audit::{AuditOutcome, AuditQuery};

    const DAY0: u64 = 20_800 * SECS_PER_DAY + 12 * 3600; // 2026-12-13T12:00:00Z

    fn probe(
        name: &str,
        backend: AccountBackend,
        logged_in: bool,
        login_expires_at: Option<u64>,
    ) -> AccountHealth {
        AccountHealth {
            name: name.to_string(),
            backend,
            logged_in,
            login_expires_at,
        }
    }

    #[test]
    fn recheck_clears_transient_failures_only() {
        let mut first = vec![
            probe("blip", AccountBackend::Agy, false, None),
            probe("down", AccountBackend::Agy, false, None),
            probe("ok", AccountBackend::Claude, true, Some(DAY0)),
        ];
        let second = vec![
            probe("blip", AccountBackend::Agy, true, None),
            probe("down", AccountBackend::Agy, false, None),
        ];
        merge_recheck(&mut first, &second);
        assert!(first[0].logged_in);
        assert!(!first[1].logged_in);
        assert!(first[2].logged_in);
    }

    #[test]
    fn first_boot_logged_out_alerts_once_then_dedups_until_recovery() {
        let mut state = HealthMonitorState::default();

        // First observation after boot: healthy claude + logged-out agy.
        let alerts = evaluate_probes(
            &mut state,
            &[
                probe(
                    "c1",
                    AccountBackend::Claude,
                    true,
                    Some(DAY0 + 30 * SECS_PER_DAY),
                ),
                probe("g1", AccountBackend::Agy, false, None),
            ],
            DAY0,
        );
        assert_eq!(
            alerts,
            vec![HealthAlert::LoggedOut {
                account: "g1".to_string(),
                backend: AccountBackend::Agy,
            }]
        );

        // Next tick with same state emits nothing.
        let alerts = evaluate_probes(
            &mut state,
            &[
                probe(
                    "c1",
                    AccountBackend::Claude,
                    true,
                    Some(DAY0 + 30 * SECS_PER_DAY),
                ),
                probe("g1", AccountBackend::Agy, false, None),
            ],
            DAY0 + 3600,
        );
        assert!(alerts.is_empty());

        // g1 recovers, c1 drops out.
        let alerts = evaluate_probes(
            &mut state,
            &[
                probe("c1", AccountBackend::Claude, false, None),
                probe("g1", AccountBackend::Agy, true, None),
            ],
            DAY0 + 7200,
        );
        assert_eq!(
            alerts,
            vec![
                HealthAlert::LoggedOut {
                    account: "c1".to_string(),
                    backend: AccountBackend::Claude,
                },
                HealthAlert::Recovered {
                    account: "g1".to_string(),
                    backend: AccountBackend::Agy,
                },
            ]
        );
    }

    #[test]
    fn expiry_warning_triggers_within_7_days_once_per_calendar_day() {
        let mut state = HealthMonitorState::default();
        let expires_at = DAY0 + 3 * SECS_PER_DAY;

        // > 7 days out: no warning.
        let far = evaluate_probes(
            &mut state,
            &[probe(
                "work",
                AccountBackend::Claude,
                true,
                Some(DAY0 + 8 * SECS_PER_DAY),
            )],
            DAY0,
        );
        assert!(far.is_empty());

        // Within 7 days (3 days remaining): warns once today.
        let first = evaluate_probes(
            &mut state,
            &[probe(
                "work",
                AccountBackend::Claude,
                true,
                Some(expires_at),
            )],
            DAY0 + 3600,
        );
        assert_eq!(
            first,
            vec![HealthAlert::LoginExpiring {
                account: "work".to_string(),
                backend: AccountBackend::Claude,
                expires_at,
                days_remaining: 3,
            }]
        );

        // Same UTC calendar day: deduplicated.
        let same_day = evaluate_probes(
            &mut state,
            &[probe(
                "work",
                AccountBackend::Claude,
                true,
                Some(expires_at),
            )],
            DAY0 + 6 * 3600,
        );
        assert!(same_day.is_empty());

        // Next UTC calendar day: warns again with updated day count.
        let next_day = evaluate_probes(
            &mut state,
            &[probe(
                "work",
                AccountBackend::Claude,
                true,
                Some(expires_at),
            )],
            DAY0 + SECS_PER_DAY,
        );
        assert_eq!(
            next_day,
            vec![HealthAlert::LoginExpiring {
                account: "work".to_string(),
                backend: AccountBackend::Claude,
                expires_at,
                days_remaining: 2,
            }]
        );
    }

    #[test]
    fn logged_out_claude_and_agy_never_emit_expiry_warning() {
        let mut state = HealthMonitorState::default();
        let soon = DAY0 + 2 * SECS_PER_DAY;
        let alerts = evaluate_probes(
            &mut state,
            &[
                probe("c-out", AccountBackend::Claude, false, Some(soon)),
                probe("g-ok", AccountBackend::Agy, true, Some(soon)),
                probe("oai-ok", AccountBackend::Chatgpt, true, Some(soon)),
            ],
            DAY0,
        );
        assert_eq!(
            alerts,
            vec![HealthAlert::LoggedOut {
                account: "c-out".to_string(),
                backend: AccountBackend::Claude,
            }]
        );
    }

    #[test]
    fn chatgpt_health_alerts_use_chatgpt_label_and_recover() {
        let mut state = HealthMonitorState::default();
        let down = evaluate_probes(
            &mut state,
            &[probe("oai", AccountBackend::Chatgpt, false, None)],
            DAY0,
        );
        assert_eq!(
            down,
            vec![HealthAlert::LoggedOut {
                account: "oai".to_string(),
                backend: AccountBackend::Chatgpt,
            }]
        );
        assert_eq!(
            format_alert_text(&down[0]),
            "⚠️ Hesap oturumu düştü: oai (chatgpt). Yeniden giriş: `mini_harness account cli oai` (host üzerinde)."
        );

        let rec = evaluate_probes(
            &mut state,
            &[probe("oai", AccountBackend::Chatgpt, true, None)],
            DAY0 + 3600,
        );
        assert_eq!(
            rec,
            vec![HealthAlert::Recovered {
                account: "oai".to_string(),
                backend: AccountBackend::Chatgpt,
            }]
        );
        assert_eq!(
            format_alert_text(&rec[0]),
            "✅ Hesap oturumu geri geldi: oai (chatgpt)."
        );
    }

    #[test]
    fn format_alert_text_matches_spec_and_redacts_secrets() {
        let out = format_alert_text(&HealthAlert::LoggedOut {
            account: "work".to_string(),
            backend: AccountBackend::Claude,
        });
        assert_eq!(
            out,
            "⚠️ Hesap oturumu düştü: work (claude). Yeniden giriş: `mini_harness account cli work` (host üzerinde)."
        );

        let rec = format_alert_text(&HealthAlert::Recovered {
            account: "gem".to_string(),
            backend: AccountBackend::Agy,
        });
        assert_eq!(rec, "✅ Hesap oturumu geri geldi: gem (agy).");

        // 2027-01-08T05:13:30Z = 1_799_385_210
        let exp = format_alert_text(&HealthAlert::LoginExpiring {
            account: "work".to_string(),
            backend: AccountBackend::Claude,
            expires_at: 1_799_385_210,
            days_remaining: 4,
        });
        assert_eq!(
            exp,
            "⏳ work (claude) girişi 2027-01-08 tarihinde sona eriyor (4 gün). `mini_harness account cli work` ile yenile."
        );
    }

    #[tokio::test]
    async fn dispatch_alerts_records_audit_events_without_telegram() {
        let audit = AuditLog::memory();
        let alerts = vec![
            HealthAlert::LoggedOut {
                account: "work".to_string(),
                backend: AccountBackend::Claude,
            },
            HealthAlert::Recovered {
                account: "gem".to_string(),
                backend: AccountBackend::Agy,
            },
            HealthAlert::LoginExpiring {
                account: "work".to_string(),
                backend: AccountBackend::Claude,
                expires_at: 1_799_385_210,
                days_remaining: 5,
            },
        ];

        dispatch_alerts(&alerts, None, &audit).await;

        let records = audit.recent(&AuditQuery::default());
        assert_eq!(records.len(), 3);
        // `recent` returns newest first.
        assert_eq!(records[0].action, "account.health.login_expiring");
        assert_eq!(records[0].outcome, AuditOutcome::Ok);
        assert_eq!(records[0].actor, AuditActor::system());
        assert_eq!(records[0].target.as_deref(), Some("work"));
        assert_eq!(
            records[0].detail,
            json!({ "account": "work", "backend": "claude", "expires_at": 1_799_385_210u64 })
        );

        assert_eq!(records[1].action, "account.health.recovered");
        assert_eq!(records[1].target.as_deref(), Some("gem"));
        assert_eq!(
            records[1].detail,
            json!({ "account": "gem", "backend": "agy" })
        );

        assert_eq!(records[2].action, "account.health.logged_out");
        assert_eq!(records[2].target.as_deref(), Some("work"));
        assert_eq!(
            records[2].detail,
            json!({ "account": "work", "backend": "claude" })
        );
    }
}
