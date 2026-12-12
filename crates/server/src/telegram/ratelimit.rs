//! Outbound Telegram rate limiter (token buckets + 429 `retry_after` pauses).
//!
//! Enforces:
//! - Global cap: 25 messages / second
//! - Private chat (`chat_id > 0`): 1 message / second
//! - Group/supergroup (`chat_id < 0`): 18 messages / minute
//! - Per-chat and global `retry_after` pause windows triggered by HTTP 429 responses.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const GLOBAL_RATE_PER_SEC: f64 = 25.0;
const GLOBAL_BURST: f64 = 25.0;
const PRIVATE_RATE_PER_SEC: f64 = 1.0;
const PRIVATE_BURST: f64 = 2.0;
const GROUP_RATE_PER_SEC: f64 = 18.0 / 60.0;
const GROUP_BURST: f64 = 3.0;
const MAX_TRACKED_CHATS: usize = 512;

#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last: Instant,
    paused_until: Option<Instant>,
}

impl Bucket {
    fn new(capacity: f64, refill_per_sec: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            capacity,
            refill_per_sec,
            last: now,
            paused_until: None,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            self.last = now;
        }
    }

    fn wait_needed(&mut self, now: Instant) -> Duration {
        self.refill(now);
        let pause_wait = self
            .paused_until
            .and_then(|until| until.checked_duration_since(now))
            .unwrap_or(Duration::ZERO);
        let token_wait = if self.tokens >= 1.0 {
            Duration::ZERO
        } else {
            let missing = 1.0 - self.tokens;
            Duration::from_secs_f64((missing / self.refill_per_sec).max(0.001))
        };
        pause_wait.max(token_wait)
    }

    fn consume(&mut self, now: Instant) {
        self.refill(now);
        self.tokens = (self.tokens - 1.0).max(0.0);
    }

    fn pause(&mut self, dur: Duration, now: Instant) {
        let until = now + dur;
        self.paused_until = Some(match self.paused_until {
            Some(prev) => prev.max(until),
            None => until,
        });
    }
}

struct LimiterState {
    global: Bucket,
    chats: HashMap<i64, Bucket>,
}

pub struct OutboundRateLimiter {
    state: Mutex<LimiterState>,
}

impl Default for OutboundRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl OutboundRateLimiter {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            state: Mutex::new(LimiterState {
                global: Bucket::new(GLOBAL_BURST, GLOBAL_RATE_PER_SEC, now),
                chats: HashMap::new(),
            }),
        }
    }

    /// Waits until sending one message to `chat_id` complies with global, per-chat, and
    /// `retry_after` pause limits, then consumes one token.
    pub async fn acquire(&self, chat_id: i64) {
        loop {
            let wait = self.try_acquire_at(chat_id, Instant::now());
            if wait.is_zero() {
                return;
            }
            tokio::time::sleep(wait).await;
        }
    }

    /// Consumes a token for `chat_id` right now if one is available; never waits. Used by
    /// progress edits so they can skip a tick instead of queueing ahead of approval cards.
    pub fn try_acquire_now(&self, chat_id: i64) -> bool {
        self.try_acquire_at(chat_id, Instant::now()).is_zero()
    }

    /// Attempts to consume a token at `now`; returns `Duration::ZERO` on success or the
    /// minimum delay before retrying.
    pub fn try_acquire_at(&self, chat_id: i64, now: Instant) -> Duration {
        let mut st = self.state.lock().expect("ratelimit lock poisoned");
        let global_wait = st.global.wait_needed(now);
        let chat_wait = chat_bucket(&mut st.chats, chat_id, now).wait_needed(now);
        let wait = global_wait.max(chat_wait);
        if wait.is_zero() {
            st.global.consume(now);
            chat_bucket(&mut st.chats, chat_id, now).consume(now);
        }
        wait
    }

    /// Pauses outbound messages to `chat_id` for `dur` (e.g. per-chat HTTP 429 `retry_after`).
    pub fn pause_chat(&self, chat_id: i64, dur: Duration) {
        self.pause_chat_at(chat_id, dur, Instant::now());
    }

    pub fn pause_chat_at(&self, chat_id: i64, dur: Duration, now: Instant) {
        let mut st = self.state.lock().expect("ratelimit lock poisoned");
        chat_bucket(&mut st.chats, chat_id, now).pause(dur, now);
    }

    /// Pauses all outbound messages globally for `dur`.
    pub fn pause_global(&self, dur: Duration) {
        self.pause_global_at(dur, Instant::now());
    }

    pub fn pause_global_at(&self, dur: Duration, now: Instant) {
        let mut st = self.state.lock().expect("ratelimit lock poisoned");
        st.global.pause(dur, now);
    }
}

fn chat_bucket<'a>(
    chats: &'a mut HashMap<i64, Bucket>,
    chat_id: i64,
    now: Instant,
) -> &'a mut Bucket {
    if !chats.contains_key(&chat_id) && chats.len() >= MAX_TRACKED_CHATS {
        // Evict oldest inactive bucket to keep memory bounded.
        if let Some(oldest_key) = chats.iter().min_by_key(|(_, b)| b.last).map(|(k, _)| *k) {
            chats.remove(&oldest_key);
        }
    }
    chats.entry(chat_id).or_insert_with(|| {
        if chat_id > 0 {
            Bucket::new(PRIVATE_BURST, PRIVATE_RATE_PER_SEC, now)
        } else {
            Bucket::new(GROUP_BURST, GROUP_RATE_PER_SEC, now)
        }
    })
}

#[cfg(test)]
mod try_acquire_now_tests {
    use super::*;

    #[test]
    fn try_acquire_now_never_waits_and_drains_the_burst() {
        let rl = OutboundRateLimiter::new();
        // Private chats start with a burst of 2 tokens.
        assert!(rl.try_acquire_now(42));
        assert!(rl.try_acquire_now(42));
        assert!(!rl.try_acquire_now(42));
        // Another chat is unaffected.
        assert!(rl.try_acquire_now(43));
    }

    #[test]
    fn try_acquire_now_respects_chat_pause() {
        let rl = OutboundRateLimiter::new();
        rl.pause_chat(7, Duration::from_secs(30));
        assert!(!rl.try_acquire_now(7));
    }
}
