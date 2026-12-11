//! Reply-origin capability handles and rate limits for `fleet/tg_send`.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use harness_core::fleet::proto::{OriginRef, TgSendError};
use harness_core::sync::lock_or_recover;

const HARD_TTL: Duration = Duration::from_secs(2 * 3600);
const END_TURN_GRACE: Duration = Duration::from_secs(15 * 60);
const BUCKET_BURST: u32 = 3;
const BUCKET_REFILL_INTERVAL: Duration = Duration::from_secs(5);
const MAX_SENT_PER_ORIGIN: u32 = 30;
const CHAT_WINDOW: Duration = Duration::from_secs(60);
const CHAT_MAX_PER_MIN: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayTarget {
    pub chat_id: i64,
    pub thread_id: Option<i64>,
    pub project_id: String,
    pub turn_id: String,
}

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: u32,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(now: Instant) -> Self {
        Self {
            tokens: BUCKET_BURST,
            last_refill: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_refill);
        let interval_nanos = BUCKET_REFILL_INTERVAL.as_nanos();
        let gained = elapsed.as_nanos() / interval_nanos;
        if gained == 0 {
            return;
        }
        let total = u128::from(self.tokens).saturating_add(gained);
        if total >= u128::from(BUCKET_BURST) {
            self.tokens = BUCKET_BURST;
            self.last_refill = now;
        } else {
            self.tokens = total as u32;
            self.last_refill += BUCKET_REFILL_INTERVAL * (gained as u32);
        }
    }

    fn retry_after_secs(&self, now: Instant) -> u32 {
        let next_refill = self.last_refill + BUCKET_REFILL_INTERVAL;
        duration_to_retry_secs(next_refill.saturating_duration_since(now))
    }
}

fn duration_to_retry_secs(wait: Duration) -> u32 {
    let secs = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() > 0));
    u32::try_from(secs.max(1)).unwrap_or(u32::MAX)
}

struct OriginBinding {
    chat_id: i64,
    thread_id: Option<i64>,
    project_id: String,
    worker_id: String,
    turn_id: String,
    created_at: Instant,
    expires_at: Instant,
    bucket: TokenBucket,
    sent_total: u32,
}

#[derive(Default)]
struct OriginMaps {
    by_ref: HashMap<OriginRef, OriginBinding>,
    current_by_project: HashMap<String, OriginRef>,
    per_chat_window: HashMap<i64, VecDeque<Instant>>,
}

#[derive(Default)]
pub struct OriginRegistry {
    maps: Mutex<OriginMaps>,
}

impl OriginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mints a fresh [`OriginRef`] for a project turn, cancelling any prior handle for `project_id`.
    pub fn mint(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        project_id: String,
        worker_id: String,
        turn_id: String,
    ) -> anyhow::Result<OriginRef> {
        let origin_ref = OriginRef::generate()?;
        let now = Instant::now();
        let mut maps = lock_or_recover(&self.maps, "origin_registry");
        if let Some(prev) = maps
            .current_by_project
            .insert(project_id.clone(), origin_ref.clone())
        {
            maps.by_ref.remove(&prev);
        }
        maps.by_ref.insert(
            origin_ref.clone(),
            OriginBinding {
                chat_id,
                thread_id,
                project_id,
                worker_id,
                turn_id,
                created_at: now,
                expires_at: now + HARD_TTL,
                bucket: TokenBucket::new(now),
                sent_total: 0,
            },
        );
        Ok(origin_ref)
    }

    /// Verifies capability ownership, expiry, and rate limits using the authenticated
    /// `conn_worker_id` (never a worker id claimed inside a message).
    pub fn authorize(
        &self,
        r: &OriginRef,
        conn_worker_id: &str,
        now: Instant,
    ) -> Result<RelayTarget, TgSendError> {
        let mut maps = lock_or_recover(&self.maps, "origin_registry");
        let OriginMaps {
            by_ref,
            current_by_project,
            per_chat_window,
        } = &mut *maps;

        let Some(binding) = by_ref.get_mut(r) else {
            return Err(TgSendError::Forbidden);
        };
        if binding.worker_id != conn_worker_id {
            return Err(TgSendError::Forbidden);
        }
        if now >= binding.expires_at {
            let project_id = binding.project_id.clone();
            by_ref.remove(r);
            if current_by_project.get(&project_id) == Some(r) {
                current_by_project.remove(&project_id);
            }
            return Err(TgSendError::Expired);
        }
        if binding.sent_total >= MAX_SENT_PER_ORIGIN {
            return Err(TgSendError::RateLimited {
                retry_after_secs: 60,
            });
        }

        binding.bucket.refill(now);
        if binding.bucket.tokens == 0 {
            return Err(TgSendError::RateLimited {
                retry_after_secs: binding.bucket.retry_after_secs(now),
            });
        }

        let window = per_chat_window.entry(binding.chat_id).or_default();
        while let Some(&oldest) = window.front() {
            if now.saturating_duration_since(oldest) >= CHAT_WINDOW {
                window.pop_front();
            } else {
                break;
            }
        }
        if window.len() >= CHAT_MAX_PER_MIN {
            let retry_after_secs = window
                .front()
                .map(|&oldest| {
                    duration_to_retry_secs((oldest + CHAT_WINDOW).saturating_duration_since(now))
                })
                .unwrap_or(60);
            return Err(TgSendError::RateLimited { retry_after_secs });
        }

        binding.bucket.tokens -= 1;
        binding.sent_total += 1;
        window.push_back(now);

        Ok(RelayTarget {
            chat_id: binding.chat_id,
            thread_id: binding.thread_id,
            project_id: binding.project_id.clone(),
            turn_id: binding.turn_id.clone(),
        })
    }

    /// Shortens `r`'s expiry to at most `now + 15min` (never past `created_at + 2h`).
    pub fn end_turn(&self, r: &OriginRef, now: Instant) {
        let mut maps = lock_or_recover(&self.maps, "origin_registry");
        if let Some(binding) = maps.by_ref.get_mut(r) {
            let capped = (binding.created_at + HARD_TTL).min(now + END_TURN_GRACE);
            binding.expires_at = binding.expires_at.min(capped);
        }
    }

    /// Revokes the active ref and all bindings for `project_id`.
    pub fn revoke_project(&self, project_id: &str) {
        let mut maps = lock_or_recover(&self.maps, "origin_registry");
        maps.current_by_project.remove(project_id);
        maps.by_ref
            .retain(|_, binding| binding.project_id != project_id);
    }

    /// Revokes all bindings targeting `chat_id` and clears its chat rate window.
    pub fn revoke_chat(&self, chat_id: i64) {
        let mut maps = lock_or_recover(&self.maps, "origin_registry");
        let OriginMaps {
            by_ref,
            current_by_project,
            per_chat_window,
        } = &mut *maps;
        by_ref.retain(|_, binding| binding.chat_id != chat_id);
        current_by_project.retain(|_, origin_ref| by_ref.contains_key(origin_ref));
        per_chat_window.remove(&chat_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mint(
        reg: &OriginRegistry,
        chat_id: i64,
        project: &str,
        worker: &str,
        turn: &str,
    ) -> OriginRef {
        reg.mint(chat_id, Some(7), project.into(), worker.into(), turn.into())
            .unwrap()
    }

    #[test]
    fn mint_cancels_previous_ref_for_same_project() {
        let reg = OriginRegistry::new();
        let first = mint(&reg, 100, "proj-a", "w-1", "turn-1");
        let second = mint(&reg, 100, "proj-a", "w-1", "turn-2");
        let now = Instant::now();

        assert_eq!(
            reg.authorize(&first, "w-1", now),
            Err(TgSendError::Forbidden)
        );
        let target = reg.authorize(&second, "w-1", now).unwrap();
        assert_eq!(target.turn_id, "turn-2");
        assert_eq!(target.chat_id, 100);
        assert_eq!(target.thread_id, Some(7));
    }

    #[test]
    fn worker_mismatch_returns_forbidden_without_consuming_ref() {
        let reg = OriginRegistry::new();
        let origin = mint(&reg, 100, "proj-a", "w-1", "turn-1");
        let now = Instant::now();

        assert_eq!(
            reg.authorize(&origin, "w-2", now),
            Err(TgSendError::Forbidden)
        );
        assert!(reg.authorize(&origin, "w-1", now).is_ok());
    }

    #[test]
    fn expired_hard_ttl_and_end_turn_grace() {
        let reg = OriginRegistry::new();
        let origin = mint(&reg, 100, "proj-a", "w-1", "turn-1");
        let t0 = Instant::now();

        // Still valid before 2h hard cap.
        assert!(
            reg.authorize(&origin, "w-1", t0 + Duration::from_secs(7199))
                .is_ok()
        );
        // Expired at 2h hard cap (plus margin for Instant::now() inside mint).
        assert_eq!(
            reg.authorize(&origin, "w-1", t0 + Duration::from_secs(7205)),
            Err(TgSendError::Expired)
        );
        // Once removed on expiry, subsequent calls see Forbidden.
        assert_eq!(
            reg.authorize(&origin, "w-1", t0 + Duration::from_secs(7205)),
            Err(TgSendError::Forbidden)
        );

        let origin2 = mint(&reg, 100, "proj-b", "w-1", "turn-2");
        let t1 = Instant::now();
        reg.end_turn(&origin2, t1);
        assert!(
            reg.authorize(&origin2, "w-1", t1 + Duration::from_secs(899))
                .is_ok()
        );
        assert_eq!(
            reg.authorize(&origin2, "w-1", t1 + Duration::from_secs(901)),
            Err(TgSendError::Expired)
        );
    }

    #[test]
    fn per_origin_burst_of_three_and_refill() {
        let reg = OriginRegistry::new();
        let origin = mint(&reg, 100, "proj-a", "w-1", "turn-1");
        let t0 = Instant::now();

        for _ in 0..3 {
            assert!(reg.authorize(&origin, "w-1", t0).is_ok());
        }
        assert!(matches!(
            reg.authorize(&origin, "w-1", t0),
            Err(TgSendError::RateLimited { retry_after_secs }) if (1..=5).contains(&retry_after_secs)
        ));

        // 5 seconds later, 1 token has refilled.
        let t1 = t0 + Duration::from_secs(5);
        assert!(reg.authorize(&origin, "w-1", t1).is_ok());
        assert!(matches!(
            reg.authorize(&origin, "w-1", t1),
            Err(TgSendError::RateLimited { .. })
        ));
    }

    #[test]
    fn per_origin_thirty_per_turn_cap() {
        let reg = OriginRegistry::new();
        let origin = mint(&reg, 100, "proj-a", "w-1", "turn-1");
        let mut now = Instant::now();

        for i in 0..30 {
            if i > 0 && i % 3 == 0 {
                // Advance enough to refill bucket and clear 60s chat window every 15 msgs.
                now += Duration::from_secs(65);
            }
            assert!(reg.authorize(&origin, "w-1", now).is_ok(), "failed at {i}");
        }

        now += Duration::from_secs(120);
        assert_eq!(
            reg.authorize(&origin, "w-1", now),
            Err(TgSendError::RateLimited {
                retry_after_secs: 60
            })
        );
    }

    #[test]
    fn per_chat_twenty_per_minute_cap_shared_across_projects() {
        let reg = OriginRegistry::new();
        let t0 = Instant::now();
        // 7 projects on the same chat, 3 burst messages each = 21 attempts; 21st hits 20/min cap.
        let mut origins = Vec::new();
        for idx in 0..7 {
            origins.push(mint(&reg, 555, &format!("proj-{idx}"), "w-1", "turn-1"));
        }

        let mut sent = 0;
        for (p_idx, origin) in origins.iter().enumerate() {
            for b in 0..3 {
                let res = reg.authorize(origin, "w-1", t0);
                if sent < 20 {
                    assert!(res.is_ok(), "p={p_idx} b={b}");
                    sent += 1;
                } else {
                    assert!(matches!(
                        res,
                        Err(TgSendError::RateLimited { retry_after_secs }) if (1..=60).contains(&retry_after_secs)
                    ));
                }
            }
        }
        assert_eq!(sent, 20);

        // After 60 seconds, the window slides forward and sending succeeds again.
        assert!(
            reg.authorize(&origins[6], "w-1", t0 + Duration::from_secs(60))
                .is_ok()
        );
    }

    #[test]
    fn revoke_project_and_revoke_chat() {
        let reg = OriginRegistry::new();
        let a1 = mint(&reg, 100, "proj-a", "w-1", "t1");
        let b1 = mint(&reg, 100, "proj-b", "w-1", "t2");
        let c1 = mint(&reg, 200, "proj-c", "w-1", "t3");
        let now = Instant::now();

        reg.revoke_project("proj-a");
        assert_eq!(reg.authorize(&a1, "w-1", now), Err(TgSendError::Forbidden));
        assert!(reg.authorize(&b1, "w-1", now).is_ok());

        reg.revoke_chat(100);
        assert_eq!(reg.authorize(&b1, "w-1", now), Err(TgSendError::Forbidden));
        assert!(reg.authorize(&c1, "w-1", now).is_ok());
    }
}
