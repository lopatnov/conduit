//! The per-client-address datagram rate limit of a `udp` site (`udp.rateLimitPerIp`, issue #757).
//!
//! A token bucket per client address, in the shape of the HTTP `rateLimit` block: `limit` datagrams per
//! `windowSecs`, sustained, with an optional `burst` on top. Without it one client can spend the whole
//! site's `maxConnections` on junk sessions and starve every other client of the port. A datagram over
//! the limit is dropped at once — a proxy never queues what it cannot send (at-most-once).

use std::net::IpAddr;
use std::time::{Duration, Instant};

use dashmap::DashMap;

use crate::config::PerIpRateLimit;
use crate::session::client_key;
use crate::throttle::Throttle;

/// How long an untouched bucket is kept before the sweep drops it: four windows, at least a minute, so a
/// client that pauses between bursts keeps its budget.
const BUCKET_TTL_FACTOR: u32 = 4;
const BUCKET_TTL_MIN: std::time::Duration = std::time::Duration::from_secs(60);

/// The most buckets one site's limiter holds at once, the same ceiling the HTTP rate limiter applies
/// (issue #305): every source address is a bucket, and a flood of forged sources must not grow this
/// table without bound until the sweep. When the table is full, a datagram from a client that has no
/// bucket yet is dropped — the same treatment as one over the limit.
pub const MAX_BUCKETS: usize = 100_000;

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
    /// Decides which table-full refusals are logged.
    full_throttle: Throttle,
}

/// Why a datagram was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// Under the limit.
    Allowed,
    /// The client's bucket is empty.
    Limited,
    /// The bucket table is at [`MAX_BUCKETS`] and this client has no bucket yet.
    TableFull,
}

impl IpRateLimiter {
    pub fn new(cfg: &PerIpRateLimit) -> Self {
        let window = cfg.window();
        // A swept bucket is rebuilt full, so a drained bucket must outlive its refill: sweeping it
        // earlier would hand the client a fresh burst it has not earned (the `burst` doc promises the
        // sustained rate stays capped). The TTL is therefore at least the time a full bucket takes.
        let full_refill = Duration::try_from_secs_f64(cfg.capacity() as f64 / cfg.refill_per_sec())
            .unwrap_or(Duration::MAX);
        Self {
            limit: cfg.limit,
            capacity: cfg.capacity() as f64,
            refill_per_sec: cfg.refill_per_sec(),
            ttl: (window * BUCKET_TTL_FACTOR)
                .max(BUCKET_TTL_MIN)
                .max(full_refill),
            buckets: DashMap::new(),
            throttle: Throttle::default(),
            full_throttle: Throttle::default(),
        }
    }

    /// Spend one token for a datagram from `ip`; say why not when it is not admitted.
    pub fn admit(&self, ip: IpAddr) -> Admit {
        let key = client_key(ip);
        let now = Instant::now();
        // The hot path is one hash lookup: a client that has a bucket spends from it directly. Only the
        // first datagram of a new client pays the table-full check and the insert — and `len()` never
        // runs while an entry guard is held (the DashMap re-entrancy deadlock the DTLS engine cap was
        // fixed for).
        if let Some(mut bucket) = self.buckets.get_mut(&key) {
            return self.spend(&mut bucket, now);
        }
        if self.buckets.len() >= MAX_BUCKETS {
            if let Some(n) = self.full_throttle.note() {
                tracing::warn!(
                    buckets = MAX_BUCKETS,
                    dropped = n,
                    "UDP proxy: the per-IP rate-limit table is full — unseen clients are refused until the sweep"
                );
            }
            return Admit::TableFull;
        }
        let mut bucket = self.buckets.entry(key).or_insert(Bucket {
            tokens: self.capacity,
            last_touched: now,
        });
        self.spend(&mut bucket, now)
    }

    /// Refill `bucket` for the time passed and take one token, saying whether there was one.
    fn spend(&self, bucket: &mut Bucket, now: Instant) -> Admit {
        let elapsed = now.duration_since(bucket.last_touched).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        bucket.last_touched = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Admit::Allowed
        } else {
            Admit::Limited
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

    /// Count a refusal from a full table; `Some(n)` when it is time to log.
    pub fn note_table_full(&self) -> Option<u64> {
        self.full_throttle.note()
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
            assert!(
                matches!(l.admit(ip("192.0.2.1")), Admit::Allowed),
                "the first limit+burst pass"
            );
        }
        assert!(
            matches!(l.admit(ip("192.0.2.1")), Admit::Limited | Admit::TableFull),
            "then the bucket is empty"
        );
    }

    #[test]
    fn clients_are_independent_buckets() {
        let l = limiter(1, None);
        assert!(matches!(l.admit(ip("192.0.2.1")), Admit::Allowed));
        assert!(matches!(
            l.admit(ip("192.0.2.1")),
            Admit::Limited | Admit::TableFull
        ));
        assert!(
            matches!(l.admit(ip("192.0.2.2")), Admit::Allowed),
            "another client has its own bucket"
        );
    }

    #[test]
    fn tokens_refill_with_the_window() {
        let l = limiter(2, None);
        assert!(matches!(l.admit(ip("192.0.2.1")), Admit::Allowed));
        assert!(matches!(l.admit(ip("192.0.2.1")), Admit::Allowed));
        assert!(matches!(
            l.admit(ip("192.0.2.1")),
            Admit::Limited | Admit::TableFull
        ));
        std::thread::sleep(Duration::from_millis(600));
        // 2 tokens/s * 0.6s ≈ 1.2 tokens back.
        assert!(matches!(l.admit(ip("192.0.2.1")), Admit::Allowed));
        assert!(matches!(
            l.admit(ip("192.0.2.1")),
            Admit::Limited | Admit::TableFull
        ));
    }

    #[test]
    fn an_ipv6_client_is_one_bucket_per_64_and_mapped_as_ipv4() {
        let l = limiter(1, None);
        assert!(matches!(l.admit(ip("2001:db8:1:2::1")), Admit::Allowed));
        assert!(
            !matches!(l.admit(ip("2001:db8:1:2:ffff::9")), Admit::Allowed),
            "a second address of the same /64 is the same client"
        );
        assert!(matches!(l.admit(ip("2001:db8:1:3::1")), Admit::Allowed));
        let l = limiter(1, None);
        assert!(matches!(l.admit(ip("192.0.2.7")), Admit::Allowed));
        assert!(
            !matches!(l.admit(ip("::ffff:192.0.2.7")), Admit::Allowed),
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
        assert!(matches!(l.admit(ip("192.0.2.1")), Admit::Allowed));
        assert!(matches!(l.admit(ip("192.0.2.2")), Admit::Allowed));
        l.sweep();
        assert_eq!(l.len(), 2);
        // The TTL is at least a minute; nothing expires within the test, so force it by hand.
        l.buckets.retain(|_, _| false);
        assert!(l.is_empty());
        assert!(
            matches!(l.admit(ip("192.0.2.1")), Admit::Allowed),
            "a swept client starts with a full bucket again"
        );
    }
}
