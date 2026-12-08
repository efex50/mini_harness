//! Per-token fixed-point millitoken bucket rate limiter for authenticated admin API requests.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// Default refill rate: 120 requests/min (2 tokens/sec).
pub const DEFAULT_RATE_LIMIT_RPM: u32 = 120;
/// Default burst capacity: 60 tokens (60_000 millitokens).
pub const DEFAULT_RATE_LIMIT_BURST: u32 = 60;
/// Standard request cost (1 token).
pub const COST_STANDARD: u32 = 1;
/// Heavy mutation cost (5 tokens).
pub const COST_HEAVY: u32 = 5;
/// Hard upper bound on distinct token buckets kept in memory.
pub const MAX_BUCKETS: usize = 4096;
/// Idle age after which a bucket is eligible for stale-first eviction when at capacity.
const STALE_BUCKET_MS: u64 = 120_000;

#[derive(Debug, Clone, Copy)]
struct TokenBucket {
    tokens_milli: u64,
    last_refill_ms: u64,
    last_seen_ms: u64,
}

/// Outcome of a rate limit check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitDecision {
    /// Request is allowed; `remaining` is whole tokens left in the bucket.
    Allowed { remaining: u32 },
    /// Request is rejected; caller should return 429 with `Retry-After: retry_after_secs`.
    Limited { retry_after_secs: u64 },
}

/// Computes the token cost of an authenticated admin request.
///
/// Exempt (`0`): `GET /api/session`, `POST /api/logout`.
/// Heavy (`5`): `POST /api/exec`, `POST /api/tokens`, `POST /api/workers/*/exec`,
///              `POST /api/tunnels`, `POST /api/tunnels/vnc`, `POST /api/tunnels/rdp`.
/// Standard (`1`): all other endpoints (including SSE connect once).
pub fn request_cost(method: &str, path: &str) -> u32 {
    if method == "GET" && path == "/api/session" {
        return 0;
    }
    if method == "POST" && path == "/api/logout" {
        return 0;
    }
    if method == "POST"
        && let Some(rest) = path.strip_prefix("/api/")
    {
        let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if matches!(
            segs.as_slice(),
            ["exec"]
                | ["tokens"]
                | ["workers", _, "exec"]
                | ["tunnels"]
                | ["tunnels", "vnc" | "rdp"]
        ) {
            return COST_HEAVY;
        }
    }
    COST_STANDARD
}

/// Per-`token_id` millitoken-bucket rate limiter.
///
/// Must only be invoked AFTER authentication succeeds so unauthenticated traffic cannot
/// fill the bounded bucket map (`MAX_BUCKETS = 4096`).
pub struct TokenRateLimiter {
    rpm: u32,
    burst: u32,
    capacity_milli: u64,
    max_buckets: usize,
    epoch: Instant,
    buckets: Mutex<HashMap<String, TokenBucket>>,
}

impl TokenRateLimiter {
    /// Creates a rate limiter from an optional RPM setting.
    ///
    /// - `None` -> default `120` rpm, burst `60`.
    /// - `Some(0)` -> disabled (always allows).
    /// - `Some(rpm)` -> `rpm` requests/min, burst `(rpm / 2).max(1)` (equals `60` for `120`).
    pub fn from_rpm(rpm_opt: Option<u32>) -> Self {
        let rpm = rpm_opt.unwrap_or(DEFAULT_RATE_LIMIT_RPM);
        if rpm == 0 {
            return Self::new(0, 0);
        }
        let burst = if rpm == DEFAULT_RATE_LIMIT_RPM {
            DEFAULT_RATE_LIMIT_BURST
        } else {
            (rpm / 2).max(1)
        };
        Self::new(rpm, burst)
    }

    pub fn new(rpm: u32, burst: u32) -> Self {
        Self::with_max_buckets(rpm, burst, MAX_BUCKETS)
    }

    pub fn with_max_buckets(rpm: u32, burst: u32, max_buckets: usize) -> Self {
        Self {
            rpm,
            burst,
            capacity_milli: u64::from(burst).saturating_mul(1000),
            max_buckets: max_buckets.max(1),
            epoch: Instant::now(),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `(rpm, burst)` for `GET /api/usage` summary reporting.
    pub fn summary(&self) -> (u32, u32) {
        (self.rpm, self.burst)
    }

    pub fn is_enabled(&self) -> bool {
        self.rpm > 0 && self.burst > 0
    }

    /// Checks and consumes `cost` tokens for `token_id` at the current monotonic clock.
    pub fn check(&self, token_id: &str, cost: u32) -> RateLimitDecision {
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        self.check_at(token_id, cost, now_ms)
    }

    /// Deterministic time-injected check for unit tests and internal use.
    pub fn check_at(&self, token_id: &str, cost: u32, now_ms: u64) -> RateLimitDecision {
        if !self.is_enabled() || cost == 0 {
            return RateLimitDecision::Allowed {
                remaining: self.burst,
            };
        }

        let mut buckets = self.buckets.lock().expect("rate limiter lock poisoned");

        if !buckets.contains_key(token_id) && buckets.len() >= self.max_buckets {
            // First evict stale buckets that haven't been seen recently.
            buckets.retain(|_, b| now_ms.saturating_sub(b.last_seen_ms) < STALE_BUCKET_MS);
            // If still at capacity, evict the single least-recently-seen bucket.
            if buckets.len() >= self.max_buckets
                && let Some(oldest_key) = buckets
                    .iter()
                    .min_by_key(|(_, b)| b.last_seen_ms)
                    .map(|(k, _)| k.clone())
            {
                buckets.remove(&oldest_key);
            }
        }

        let bucket = buckets
            .entry(token_id.to_string())
            .or_insert_with(|| TokenBucket {
                tokens_milli: self.capacity_milli,
                last_refill_ms: now_ms,
                last_seen_ms: now_ms,
            });

        // Refill using fixed-point millitokens:
        // rpm tokens / 60_000 ms == rpm * 1000 millitokens / 60_000 ms == rpm / 60 millitokens/ms.
        let elapsed_ms = now_ms.saturating_sub(bucket.last_refill_ms);
        if elapsed_ms > 0 {
            let added_milli = ((u128::from(elapsed_ms) * u128::from(self.rpm)) / 60) as u64;
            if added_milli > 0 {
                bucket.tokens_milli = bucket
                    .tokens_milli
                    .saturating_add(added_milli)
                    .min(self.capacity_milli);
                if bucket.tokens_milli >= self.capacity_milli {
                    bucket.last_refill_ms = now_ms;
                } else {
                    // Advance last_refill_ms only by the time corresponding to added_milli so
                    // fractional refill progress is preserved.
                    let consumed_ms =
                        ((u128::from(added_milli) * 60) / u128::from(self.rpm)) as u64;
                    bucket.last_refill_ms = bucket
                        .last_refill_ms
                        .saturating_add(consumed_ms.max(1))
                        .min(now_ms);
                }
            }
        }
        bucket.last_seen_ms = now_ms;

        let cost_milli = u64::from(cost).saturating_mul(1000);
        if bucket.tokens_milli >= cost_milli {
            bucket.tokens_milli -= cost_milli;
            RateLimitDecision::Allowed {
                remaining: (bucket.tokens_milli / 1000) as u32,
            }
        } else {
            let deficit_milli = cost_milli - bucket.tokens_milli;
            // Time in ms to accumulate deficit_milli: ceil(deficit_milli * 60 / rpm).
            let needed_ms = (u128::from(deficit_milli) * 60).div_ceil(u128::from(self.rpm)) as u64;
            let retry_after_secs = needed_ms.div_ceil(1000).max(1);
            RateLimitDecision::Limited { retry_after_secs }
        }
    }

    #[cfg(test)]
    fn bucket_count(&self) -> usize {
        self.buckets
            .lock()
            .expect("rate limiter lock poisoned")
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_costs_match_policy() {
        assert_eq!(request_cost("GET", "/api/session"), 0);
        assert_eq!(request_cost("POST", "/api/logout"), 0);
        assert_eq!(request_cost("GET", "/api/overview"), 1);
        assert_eq!(request_cost("GET", "/api/events"), 1);
        assert_eq!(request_cost("POST", "/api/exec"), 5);
        assert_eq!(request_cost("POST", "/api/tokens"), 5);
        assert_eq!(request_cost("POST", "/api/workers/w1/exec"), 5);
        assert_eq!(request_cost("POST", "/api/tunnels"), 5);
        assert_eq!(request_cost("POST", "/api/tunnels/vnc"), 5);
        assert_eq!(request_cost("POST", "/api/tunnels/rdp"), 5);
        assert_eq!(request_cost("GET", "/api/tokens"), 1);
        assert_eq!(request_cost("GET", "/api/tunnels"), 1);
    }

    #[test]
    fn burst_heavy_cost_refill_and_retry_after() {
        let rl = TokenRateLimiter::from_rpm(None);
        assert_eq!(rl.summary(), (120, 60));

        // 12 heavy calls (cost 5 each = 60 tokens) exhaust the burst completely.
        for i in 0..12 {
            let dec = rl.check_at("tok_a", COST_HEAVY, 1_000);
            assert_eq!(
                dec,
                RateLimitDecision::Allowed {
                    remaining: 60 - (i + 1) * 5
                }
            );
        }

        // Next standard request (cost 1) is limited; 1 token at 2 tok/s -> 500ms -> Retry-After 1s.
        assert_eq!(
            rl.check_at("tok_a", COST_STANDARD, 1_000),
            RateLimitDecision::Limited {
                retry_after_secs: 1
            }
        );
        // Heavy request (cost 5) at 0 tokens -> 2.5s -> Retry-After 3s.
        assert_eq!(
            rl.check_at("tok_a", COST_HEAVY, 1_000),
            RateLimitDecision::Limited {
                retry_after_secs: 3
            }
        );

        // Second independent token is unaffected.
        assert_eq!(
            rl.check_at("tok_b", COST_STANDARD, 1_000),
            RateLimitDecision::Allowed { remaining: 59 }
        );

        // After 500ms, tok_a has refilled 1 token (2 tok/s * 0.5s = 1).
        assert_eq!(
            rl.check_at("tok_a", COST_STANDARD, 1_500),
            RateLimitDecision::Allowed { remaining: 0 }
        );
        assert_eq!(
            rl.check_at("tok_a", COST_STANDARD, 1_500),
            RateLimitDecision::Limited {
                retry_after_secs: 1
            }
        );

        // After 30s, bucket refills back to full cap (60), never exceeding capacity.
        assert_eq!(
            rl.check_at("tok_a", COST_STANDARD, 35_000),
            RateLimitDecision::Allowed { remaining: 59 }
        );
    }

    #[test]
    fn disabled_when_rpm_is_zero() {
        let rl = TokenRateLimiter::from_rpm(Some(0));
        assert!(!rl.is_enabled());
        assert_eq!(rl.summary(), (0, 0));
        for _ in 0..500 {
            assert_eq!(
                rl.check_at("tok_a", COST_HEAVY, 0),
                RateLimitDecision::Allowed { remaining: 0 }
            );
        }
    }

    #[test]
    fn bucket_map_is_capped_at_max_buckets_with_oldest_eviction() {
        let rl = TokenRateLimiter::with_max_buckets(120, 60, MAX_BUCKETS);
        for i in 0..(MAX_BUCKETS + 50) {
            let tok = format!("tok_{i}");
            assert!(matches!(
                rl.check_at(&tok, COST_STANDARD, i as u64 * 10),
                RateLimitDecision::Allowed { .. }
            ));
        }
        assert_eq!(rl.bucket_count(), MAX_BUCKETS);
    }
}
