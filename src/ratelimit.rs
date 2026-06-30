//! Per-user in-memory token bucket (a light rate cap on asks).
//!
//! One bucket per user subject. Each bucket starts full (`capacity`) and refills continuously at
//! `refill_per_sec`; an ask consumes one token. When a bucket is empty the ask is rejected (the
//! handler returns `429`). State is purely in-process (a `Mutex<HashMap>`): it is the right tool
//! for a single-instance internal assistant, costs nothing when idle, and resets on restart — no
//! external dependency. A distributed limiter is a deferred concern, not a hypothetical to solve
//! now.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// A single user's bucket: current `tokens` and the instant they were last refilled.
struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

/// Token-bucket rate limiter keyed by user subject.
pub struct RateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl RateLimiter {
    /// Build a limiter with the given burst `capacity` and `refill_per_sec` steady rate.
    pub fn new(capacity: f64, refill_per_sec: f64) -> Self {
        RateLimiter {
            capacity: capacity.max(1.0),
            refill_per_sec: refill_per_sec.max(0.0),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Try to consume one token for `key`. Returns `true` when allowed (a token was available),
    /// `false` when the bucket is empty (rate limited). Fully synchronous — never blocks.
    pub fn allow(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().expect("ratelimit lock poisoned");
        let bucket = buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: self.capacity,
            last_refill: now,
        });
        // Refill for the elapsed time, capped at capacity.
        let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        bucket.last_refill = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empties_then_rejects() {
        // Capacity 3, no refill: exactly three asks pass, the fourth is rejected.
        let rl = RateLimiter::new(3.0, 0.0);
        assert!(rl.allow("u"));
        assert!(rl.allow("u"));
        assert!(rl.allow("u"));
        assert!(!rl.allow("u"));
        // A different user has their own independent bucket.
        assert!(rl.allow("other"));
    }
}
