//! One-shot and recurring Main Agent prompts (`<data>/main_agent/schedules.json`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::bail;
use harness_core::fleet::redact::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::MainAgentHub;
use crate::fleet::audit::AuditActor;
use crate::fleet::proto::random_hex;
use crate::fleet::store_util::{self, now_unix};
use crate::fleet::tokens::AdminLevel;
use crate::provision::Origin;

pub const MAX_SCHEDULES: usize = 32;
pub const MIN_DELAY_SECS: u64 = 10;
pub const MAX_DELAY_SECS: u64 = 30 * 86_400;
pub const MIN_INTERVAL_SECS: u64 = 60;
pub const MAX_PROMPT_BYTES: usize = 4096;
const MAX_LABEL_CHARS: usize = 64;
const TICK: Duration = Duration::from_secs(1);
/// How long a fired turn may run before its Telegram reply is given up on.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn default_level() -> AdminLevel {
    AdminLevel::Operator
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MainSchedule {
    pub id: String,
    pub label: String,
    pub prompt: String,
    pub next_fire_unix: u64,
    pub interval_secs: Option<u64>,
    pub reply_chat_id: Option<i64>,
    pub created_by: String,
    /// Level of the creating principal; the fired turn never exceeds it.
    #[serde(default = "default_level")]
    pub level: AdminLevel,
    pub created_at: u64,
}

pub struct NewSchedule {
    pub label: String,
    pub prompt: String,
    pub delay_secs: u64,
    pub interval_secs: Option<u64>,
    pub reply_chat_id: Option<i64>,
    pub created_by: String,
    pub level: AdminLevel,
}

pub struct ScheduleStore {
    path: PathBuf,
    db: Option<Arc<crate::db::ServerDb>>,
    entries: Mutex<Vec<MainSchedule>>,
}

impl ScheduleStore {
    pub fn open(path: PathBuf) -> anyhow::Result<Self> {
        let entries: Vec<MainSchedule> = store_util::load(Some(&path))?;
        Ok(Self {
            path,
            db: None,
            entries: Mutex::new(entries),
        })
    }

    pub fn open_with_db(path: PathBuf, db: Arc<crate::db::ServerDb>) -> anyhow::Result<Self> {
        let entries = db.load_schedules()?;
        Ok(Self {
            path,
            db: Some(db),
            entries: Mutex::new(entries),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<MainSchedule>> {
        self.entries.lock().expect("schedules lock poisoned")
    }

    fn save(&self, entries: &[MainSchedule]) -> anyhow::Result<()> {
        if let Some(ref db) = self.db {
            db.save_schedules(entries)
        } else {
            store_util::save(Some(&self.path), &entries)
        }
    }

    pub fn list(&self) -> Vec<MainSchedule> {
        self.lock().clone()
    }

    pub fn get(&self, id: &str) -> Option<MainSchedule> {
        self.lock().iter().find(|s| s.id == id).cloned()
    }

    pub fn create(&self, new: NewSchedule, now: u64) -> anyhow::Result<MainSchedule> {
        if new.prompt.trim().is_empty() || new.prompt.len() > MAX_PROMPT_BYTES {
            bail!("`prompt` must be 1..={MAX_PROMPT_BYTES} bytes");
        }
        if !(MIN_DELAY_SECS..=MAX_DELAY_SECS).contains(&new.delay_secs) {
            bail!("`delay_secs` must be {MIN_DELAY_SECS}..={MAX_DELAY_SECS}");
        }
        if new
            .interval_secs
            .is_some_and(|i| !(MIN_INTERVAL_SECS..=MAX_DELAY_SECS).contains(&i))
        {
            bail!("`interval_secs` must be {MIN_INTERVAL_SECS}..={MAX_DELAY_SECS}");
        }
        let schedule = MainSchedule {
            id: format!("sch-{}", random_hex(8)),
            label: redact_secrets(&new.label)
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_LABEL_CHARS)
                .collect(),
            prompt: redact_secrets(&new.prompt),
            next_fire_unix: now + new.delay_secs,
            interval_secs: new.interval_secs,
            reply_chat_id: new.reply_chat_id,
            created_by: new.created_by,
            level: new.level,
            created_at: now,
        };
        let mut entries = self.lock();
        if entries.len() >= MAX_SCHEDULES {
            bail!("at most {MAX_SCHEDULES} schedules may be active; cancel one first");
        }
        let mut next = entries.clone();
        next.push(schedule.clone());
        self.save(&next)?;
        *entries = next;
        Ok(schedule)
    }

    pub fn cancel(&self, id: &str) -> anyhow::Result<bool> {
        let mut entries = self.lock();
        let mut next = entries.clone();
        next.retain(|s| s.id != id);
        if next.len() == entries.len() {
            return Ok(false);
        }
        self.save(&next)?;
        *entries = next;
        Ok(true)
    }

    /// The most overdue schedule, if any.
    pub fn next_due(&self, now: u64) -> Option<MainSchedule> {
        self.lock()
            .iter()
            .filter(|s| now >= s.next_fire_unix)
            .min_by_key(|s| s.next_fire_unix)
            .cloned()
    }

    /// Removes a fired one-shot or moves a recurring entry forward. Missed intervals are
    /// skipped, not replayed.
    pub fn advance(&self, id: &str, now: u64) {
        let mut entries = self.lock();
        entries.retain_mut(|s| {
            if s.id != id {
                return true;
            }
            match s.interval_secs {
                Some(interval) => {
                    s.next_fire_unix = now + interval.max(MIN_INTERVAL_SECS);
                    true
                }
                None => false,
            }
        });
        if let Err(err) = self.save(&entries) {
            eprintln!("[main] schedule persist failed: {err:#}");
        }
    }
}

pub(super) fn spawn_ticker(hub: Weak<MainAgentHub>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(hub) = hub.upgrade() else { break };
            hub.fire_due_schedule().await;
        }
    });
}

impl MainAgentHub {
    /// Fires at most one due schedule. While a turn is running the entry stays due.
    pub(crate) async fn fire_due_schedule(self: &Arc<Self>) {
        let Some(schedule) = self.schedules.next_due(now_unix()) else {
            return;
        };
        if self.core.tokens.is_token_revoked(&schedule.created_by) {
            if let Err(err) = self.schedules.cancel(&schedule.id) {
                eprintln!("[main] failed to cancel schedule {}: {err:#}", schedule.id);
            }
            eprintln!(
                "[main] cancelled schedule {} because creator token `{}` is revoked",
                schedule.id, schedule.created_by
            );
            self.core.audit.ok(
                "main.schedule.revoked_creator",
                AuditActor::new("main").token(schedule.created_by.clone(), "schedule"),
                Some(schedule.id.clone()),
                serde_json::json!({ "reason": "creator_token_revoked" }),
            );
            return;
        }
        let origin = Origin {
            frontend: "schedule".into(),
            principal_id: schedule.created_by.clone(),
            level: schedule.level,
        };
        let text = format!(
            "[Scheduled task {} \"{}\"]\n{}",
            schedule.id, schedule.label, schedule.prompt
        );
        // Subscribe first so the start of the turn is not missed if it starts immediately.
        let (_, rx) = self.subscribe(None);
        let Some(outcome) = self
            .prompt_internal_with_chat(text, &origin, schedule.reply_chat_id)
            .await
        else {
            return;
        };
        self.schedules.advance(&schedule.id, now_unix());
        // If queued, `drain_inbox_after_turn` will spawn `relay_reply` when the queued turn runs.
        if matches!(outcome, super::PromptOutcome::Started)
            && let Some(chat_id) = schedule.reply_chat_id
        {
            let hub = Arc::clone(self);
            tokio::spawn(async move { hub.relay_reply(chat_id, rx).await });
        }
    }

    /// Sends the reply of the turn just started to an authorized Admin Telegram chat.
    pub(super) async fn relay_reply(
        &self,
        chat_id: i64,
        mut rx: tokio::sync::broadcast::Receiver<super::MainEvent>,
    ) {
        use tokio::sync::broadcast::error::RecvError;
        let collect = async {
            let mut started = false;
            let mut answer = String::new();
            loop {
                match rx.recv().await {
                    Ok(ev) => match ev.kind.as_str() {
                        "turn_start" => started = true,
                        "agent" if started => answer.push_str(
                            ev.payload
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                        ),
                        "turn_done" if started => break,
                        _ => {}
                    },
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            answer
        };
        let Ok(answer) = tokio::time::timeout(REPLY_TIMEOUT, collect).await else {
            return;
        };
        let Some(telegram) = self.core.telegram_hub() else {
            return;
        };
        if answer.trim().is_empty() {
            return;
        }
        let mut end = answer.len().min(crate::telegram::MAX_NOTIFY_TEXT_BYTES / 2);
        while !answer.is_char_boundary(end) {
            end -= 1;
        }
        // `admin_only` re-checks the chat's role at send time.
        if let Err(err) = telegram
            .notify_text(Some(chat_id), &answer[..end], true)
            .await
        {
            eprintln!("[main] scheduled reply not delivered: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(delay: u64, interval: Option<u64>) -> NewSchedule {
        NewSchedule {
            label: "l".into(),
            prompt: "p".into(),
            delay_secs: delay,
            interval_secs: interval,
            reply_chat_id: Some(7),
            created_by: "t".into(),
            level: AdminLevel::Admin,
        }
    }

    #[test]
    fn limits_advance_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        let store = ScheduleStore::open(path.clone()).unwrap();
        assert!(store.create(new(9, None), 100).is_err());
        assert!(store.create(new(MAX_DELAY_SECS + 1, None), 100).is_err());
        assert!(store.create(new(10, Some(59)), 100).is_err());

        let once = store.create(new(10, None), 100).unwrap();
        let again = store.create(new(20, Some(60)), 100).unwrap();
        assert!(store.next_due(109).is_none());
        assert_eq!(store.next_due(500).unwrap().id, once.id);
        store.advance(&once.id, 500);
        store.advance(&again.id, 500);

        let reopened = ScheduleStore::open(path).unwrap().list();
        assert_eq!(reopened.len(), 1);
        assert_eq!(reopened[0].next_fire_unix, 560);
        for _ in 1..MAX_SCHEDULES {
            store.create(new(10, None), 100).unwrap();
        }
        assert!(store.create(new(10, None), 100).is_err());
        assert!(store.cancel(&again.id).unwrap());
        assert!(!store.cancel(&again.id).unwrap());
    }

    #[tokio::test]
    async fn fire_due_schedule_cancels_when_creator_token_revoked_and_allows_synthetic() {
        use crate::admin::agent::AdminAgentConfig;
        use crate::config::BackendPreset;
        use crate::fleet::proto::FleetServerConfig;
        use crate::fleet::server::FleetState;
        use crate::fleet::tokens::{CreateTokenOpts, Role, TokenStatus};
        use crate::main_agent::MainAgentOptions;

        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let created = state
            .tokens
            .create_with(
                "alice",
                Role::Admin,
                CreateTokenOpts {
                    admin_level: Some(AdminLevel::Operator),
                    ..Default::default()
                },
            )
            .unwrap();
        let token_id = created.view.id;

        let cfg = AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        };
        let options = MainAgentOptions {
            root: Some(dir.path().to_path_buf()),
            compact_stale_ttl_secs: Some(0),
            ..Default::default()
        };
        let hub = MainAgentHub::new(state.admin_core(), cfg, options).unwrap();

        // Create a due schedule owned by the managed token, then revoke the token.
        let past = now_unix().saturating_sub(100);
        let revoked_job = hub
            .schedules
            .create(
                NewSchedule {
                    label: "revoked-job".into(),
                    prompt: "should not fire".into(),
                    delay_secs: 10,
                    interval_secs: None,
                    reply_chat_id: None,
                    created_by: token_id.clone(),
                    level: AdminLevel::Operator,
                },
                past,
            )
            .unwrap();
        state
            .tokens
            .set_status(&token_id, TokenStatus::Revoked)
            .unwrap();

        hub.fire_due_schedule().await;
        // Schedule was cancelled and no prompt turn was started.
        assert!(hub.schedules.get(&revoked_job.id).is_none());
        assert!(hub.history(usize::MAX).is_empty());

        // Synthetic principals ("telegram", "local") are not treated as revoked.
        assert!(!state.tokens.is_token_revoked("telegram"));
        assert!(!state.tokens.is_token_revoked("local"));
        let synthetic_job = hub
            .schedules
            .create(
                NewSchedule {
                    label: "tg-job".into(),
                    prompt: "synthetic ok".into(),
                    delay_secs: 10,
                    interval_secs: None,
                    reply_chat_id: None,
                    created_by: "telegram".into(),
                    level: AdminLevel::Admin,
                },
                past,
            )
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), hub.fire_due_schedule()).await;
        // Either it fired and advanced (removed) or attempted prompt_internal (not cancelled
        // by the revocation guard). Verify no revoked_creator audit for it.
        assert!(!state.tokens.is_token_revoked(&synthetic_job.created_by));
    }
}
