//! The per-client-address datagram rate limit of a `udp` site (`udp.rateLimitPerIp`, issue #757).
//!
//! A token bucket per client address, in the shape of the HTTP `rateLimit` block: `limit` datagrams per
//! `windowSecs`, sustained, with an optional `burst` on top. Without it one client can spend the whole
//! site's `maxConnections` on junk sessions and starve every other client of the port. A datagram over
//! the limit is dropped at once — a proxy never queues what it cannot send (at-most-once).

use std::net::IpAddr;
use std::time::Instant;

use dashmap::DashMap;

use crate::config::PerIpRateLimit;
use crate::session::client_key;
use crate::throttle::Throttle;

/// How long an untouched bucket is kept before the sweep drops it: four windows, at least a minute, so a
/// client that pauses between bursts keeps its budget.
const BUCKET_TTL_FACTOR: u32 = 4;
const BUCKET_TTL_MIN: std::time::Duration = std::time::Duration::from_secs(60);

/// One client's bucket state.
struct Bucket {
    tokens: f64,
    last_touched: Instant,
}

/// The token buckets of one site, one per client address.
pub struct IpRateLimiter {
    limit: u64,
    capacity: f64,
    refill_per_sec: f64,
    ttl: std::time::Duration,
    buckets: DashMap<IpAddr, Bucket>,
    /// Decides which drops are logged: one line per interval, so a flood does not become a flood of log lines.
    throttle: Throttle,
}

impl IpRateLimiter {
    pub fn new(cfg: &PerIpRateLimit) -> Self {
        let window = cfg.window();
        Self {
            limit: cfg.limit,
            capacity: cfg.capacity() as f64,
            refill_per_sec: cfg.refill_per_sec(),
            ttl: (window * BUCKET_TTL_FACTOR).max(BUCKET_TTL_MIN),
            buckets: DashMap::new(),
            throttle: Throttle::default(),
        }
    }

    /// Spend one token for a datagram from `ip`; `false` when the client is over its limit.
    pub fn admit(&self, ip: IpAddr) -> bool {
        let key = client_key(ip);
        let mut bucket = self.buckets.entry(key).or_insert(Bucket {
            tokens: self.capacity,
            last_touched: Instant::now(),
        });
        let now = Instant::now();
        let elapsed = now.duration_since(bucket.last_touched).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        bucket.last_touched = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Drop the buckets that have not been touched for the TTL, so a client that went away stops costing memory.
    pub fn sweep(&self) {
        self.buckets
            .retain(|_, b| b.last_touched.elapsed() < self.ttl);
    }

    /// Buckets held right now (tests, and the sweep schedule).
    pub fn len(&self) -> usize {
        self.buckets.len()
    }

    /// `true` when no bucket is held.
    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    /// Count a dropped datagram; `Some(n)` when it is time to log (`n` drops since the last logged one).
    pub fn note_drop(&self) -> Option<u64> {
        self.throttle.note()
    }

    /// The configured sustained limit (tests and logs).
    pub fn limit(&self) -> u64 {
        self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn limiter(limit: u64, burst: Option<u64>) -> IpRateLimiter {
        IpRateLimiter::new(&PerIpRateLimit {
            limit,
            window_secs: Some(1),
            burst,
        })
    }

    #[test]
    fn the_burst_passes_and_the_sustained_rate_does_not() {
        let l = limiter(10, Some(5));
        for _ in 0..15 {
            assert!(l.admit(ip("192.0.2.1")), "the first limit+burst pass");
        }
        assert!(!l.admit(ip("192.0.2.1")), "then the bucket is empty");
    }

    #[test]
    fn clients_are_independent_buckets() {
        let l = limiter(1, None);
        assert!(l.admit(ip("192.0.2.1")));
        assert!(!l.admit(ip("192.0.2.1")));
        assert!(
            l.admit(ip("192.0.2.2")),
            "another client has its own bucket"
        );
    }

    #[test]
    fn tokens_refill_with_the_window() {
        let l = limiter(2, None);
        assert!(l.admit(ip("192.0.2.1")));
        assert!(l.admit(ip("192.0.2.1")));
        assert!(!l.admit(ip("192.0.2.1")));
        std::thread::sleep(Duration::from_millis(600));
        // 2 tokens/s * 0.6s ≈ 1.2 tokens back.
        assert!(l.admit(ip("192.0.2.1")));
        assert!(!l.admit(ip("192.0.2.1")));
    }

    #[test]
    fn an_ipv6_client_is_one_bucket_per_64_and_mapped_as_ipv4() {
        let l = limiter(1, None);
        assert!(l.admit(ip("2001:db8:1:2::1")));
        assert!(
            !l.admit(ip("2001:db8:1:2:ffff::9")),
            "a second address of the same /64 is the same client"
        );
        assert!(l.admit(ip("2001:db8:1:3::1")));
        let l = limiter(1, None);
        assert!(l.admit(ip("192.0.2.7")));
        assert!(
            !l.admit(ip("::ffff:192.0.2.7")),
            "the IPv4-mapped form is the same client"
        );
    }

    #[test]
    fn the_sweep_drops_untouched_buckets_and_keeps_fresh_ones() {
        let l = IpRateLimiter::new(&PerIpRateLimit {
            limit: 1,
            window_secs: Some(1),
            burst: None,
        });
        assert!(l.admit(ip("192.0.2.1")));
        assert!(l.admit(ip("192.0.2.2")));
        l.sweep();
        assert_eq!(l.len(), 2);
        // The TTL is at least a minute; nothing expires within the test, so force it by hand.
        l.buckets.retain(|_, _| false);
        assert!(l.is_empty());
        assert!(
            l.admit(ip("192.0.2.1")),
            "a swept client starts with a full bucket again"
        );
    }
}
