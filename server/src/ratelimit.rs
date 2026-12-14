//! Token-bucket rate limiting (per user and per IP).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// A single token bucket.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    capacity: f64,
    refill_per_sec: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(capacity: f64, refill_per_sec: f64) -> Self {
        Self {
            capacity,
            refill_per_sec,
            tokens: capacity,
            last: Instant::now(),
        }
    }

    /// Tries to take one token at time `now`.
    pub fn try_take(&mut self, now: Instant) -> bool {
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Keyed buckets (one per user id / IP string).
#[derive(Debug)]
pub struct RateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    buckets: Mutex<HashMap<String, TokenBucket>>,
}

impl RateLimiter {
    pub fn new(capacity: f64, refill_per_sec: f64) -> Self {
        Self {
            capacity,
            refill_per_sec,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Like `check`, but on refusal returns whole seconds to wait.
    pub fn check_wait(&self, key: &str) -> Option<u64> {
        let mut buckets = self.buckets.lock().expect("rate limiter lock");
        let bucket = buckets
            .entry(key.to_string())
            .or_insert_with(|| TokenBucket::new(self.capacity, self.refill_per_sec));
        if bucket.try_take(Instant::now()) {
            None
        } else if self.refill_per_sec > 0.0 {
            Some(((1.0 - bucket.tokens) / self.refill_per_sec).ceil() as u64)
        } else {
            Some(0)
        }
    }

    /// Returns true if `key` may proceed.
    pub fn check(&self, key: &str) -> bool {
        let mut buckets = self.buckets.lock().expect("rate limiter lock");
        // Opportunistic cleanup so the map cannot grow without bound.
        if buckets.len() > 10_000 {
            buckets.retain(|_, b| b.tokens < b.capacity);
        }
        buckets
            .entry(key.to_string())
            .or_insert_with(|| TokenBucket::new(self.capacity, self.refill_per_sec))
            .try_take(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn bucket_allows_burst_then_blocks_then_refills() {
        let t0 = Instant::now();
        let mut bucket = TokenBucket::new(3.0, 1.0);
        assert!(bucket.try_take(t0));
        assert!(bucket.try_take(t0));
        assert!(bucket.try_take(t0));
        assert!(!bucket.try_take(t0), "burst exhausted");
        assert!(
            bucket.try_take(t0 + Duration::from_secs(2)),
            "refilled after 2s"
        );
        assert!(bucket.try_take(t0 + Duration::from_secs(2)));
        assert!(!bucket.try_take(t0 + Duration::from_secs(2)));
    }

    #[test]
    fn limiter_is_per_key() {
        let limiter = RateLimiter::new(1.0, 0.0);
        assert!(limiter.check("user-a"));
        assert!(!limiter.check("user-a"));
        assert!(limiter.check("user-b"), "other key unaffected");
    }
}
