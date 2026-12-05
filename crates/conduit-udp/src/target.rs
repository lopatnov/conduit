//! How one `udp.targets` entry is read: a host with its own port, or (on a port-range site) a host alone.
//!
//! The grammar is the one both passthrough transports share and lives in
//! [`conduit_config_core::target`]; the UDP proxy re-exports it under its historical name, so
//! `crate::target::Target` and every path through it keep resolving. What is UDP's own is the pinned
//! target set below: the site's targets with the round-robin/random pickers and the re-home marks.

pub use conduit_config_core::target::{validate_targets, Target};

#[cfg(feature = "udp")]
mod pinned {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::Target;
    use crate::config::UdpConfig;

    /// How long a target that failed is passed over while another one is available (the TCP proxy's `DOWN_FOR`,
    /// issue #725): a dead target must not cost a failed send per session.
    const DOWN_FOR: Duration = Duration::from_secs(5);

    // ── Targets ────────────────────────────────────────────────────────────────

    /// One upstream target: parsed once, when the proxy is built (a datagram must not re-read the form).
    pub(crate) struct TargetSpec {
        /// The target as written, which the log lines name.
        pub(crate) raw: String,
        kind: TargetKind,
    }

    enum TargetKind {
        /// `host:port` — send to the text as it is written. An unparsable text is kept verbatim too: a validated
        /// config never holds one (`validate_udp` refuses what would not work), and refusing to send at all would
        /// turn a typo noticed in the logs into a site that serves nothing.
        Verbatim,
        /// A bare host on a port-range site, normalized by [`super::Target::parse`] (an IPv6 address comes bracketed, so
        /// that joining the port keeps a valid address): send to `{host}:{the port the client sent to}`.
        BareHost(String),
    }

    /// The targets of one site, with the pin and the re-home pickers.
    pub(crate) struct TargetSet {
        pub(crate) targets: Vec<TargetSpec>,
        random: bool,
        /// The round-robin counter: one global sequence for the site, like the TCP proxy's.
        rr: AtomicUsize,
        /// The seed of the random pick (an xorshift, so no dependency is pulled in for one `random` arm).
        rng: AtomicU64,
        /// Milliseconds after `started` until which a target is passed over (`DOWN_FOR` after a failure).
        down_until_ms: Vec<AtomicU64>,
        started: std::time::Instant,
    }

    impl TargetSet {
        pub(crate) fn new(cfg: &UdpConfig) -> Self {
            let targets: Vec<TargetSpec> = cfg
                .targets
                .iter()
                .map(|raw| TargetSpec {
                    kind: match Target::parse(raw) {
                        Some(Target::SamePort(host)) => TargetKind::BareHost(host.to_string()),
                        _ => TargetKind::Verbatim,
                    },
                    raw: raw.clone(),
                })
                .collect();
            let random = cfg
                .strategy
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case("random"))
                .unwrap_or(false);
            let seed = cfg.targets.len() as u64
                ^ std::process::id() as u64
                ^ u64::from(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos())
                        .unwrap_or(0),
                );
            Self {
                down_until_ms: targets.iter().map(|_| AtomicU64::new(0)).collect(),
                targets,
                random,
                rr: AtomicUsize::new(0),
                rng: AtomicU64::new(seed | 1),
                started: std::time::Instant::now(),
            }
        }

        pub(crate) fn len(&self) -> usize {
            self.targets.len()
        }

        fn now_ms(&self) -> u64 {
            self.started.elapsed().as_millis() as u64
        }

        /// Mark a target down for [`DOWN_FOR`]: new picks pass it over while another one is up.
        pub(crate) fn mark_down(&self, idx: usize) {
            self.down_until_ms[idx].store(
                self.now_ms() + DOWN_FOR.as_millis() as u64,
                Ordering::Relaxed,
            );
        }

        fn is_down(&self, idx: usize, now_ms: u64) -> bool {
            self.down_until_ms[idx].load(Ordering::Relaxed) > now_ms
        }

        fn next_random(&self) -> usize {
            // xorshift64star: one multiply, no dependency.
            let mut x = self.rng.load(Ordering::Relaxed);
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.rng.store(x, Ordering::Relaxed);
            (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize
        }

        /// The address to send to for a datagram that arrived on `client_port` (always known: the listening
        /// socket's port). `None` only for a target that resolves to nothing, which a validated config never holds.
        fn address_of(&self, idx: usize, client_port: Option<u16>) -> Option<String> {
            match &self.targets[idx].kind {
                TargetKind::Verbatim => Some(self.targets[idx].raw.clone()),
                TargetKind::BareHost(host) => client_port.map(|port| format!("{host}:{port}")),
            }
        }

        /// Pin a new session: a target that is up when possible, chosen round-robin or at random.
        pub(crate) fn pick(&self, client_port: Option<u16>) -> Option<(usize, String)> {
            if self.targets.is_empty() {
                return None;
            }
            let now = self.now_ms();
            let up: Vec<usize> = (0..self.len()).filter(|i| !self.is_down(*i, now)).collect();
            // All down (a total outage): pick among them anyway, or the site would never recover on its own.
            let pool = if up.is_empty() {
                (0..self.len()).collect::<Vec<_>>()
            } else {
                up
            };
            let idx = if self.random {
                self.next_random() % pool.len()
            } else {
                self.rr.fetch_add(1, Ordering::Relaxed) % pool.len()
            };
            let idx = pool[idx];
            self.address_of(idx, client_port).map(|addr| (idx, addr))
        }

        /// The next target a retry may use: not tried for this datagram yet, and up when one is. Each target is
        /// tried at most once per datagram — the bound that keeps a retry from becoming a storm.
        pub(crate) fn pick_untried(
            &self,
            tried: &[bool],
            client_port: Option<u16>,
        ) -> Option<(usize, String)> {
            let now = self.now_ms();
            let mut any_untried = None;
            for (i, was_tried) in tried.iter().enumerate() {
                if *was_tried {
                    continue;
                }
                if !self.is_down(i, now) {
                    return self.address_of(i, client_port).map(|addr| (i, addr));
                }
                any_untried = any_untried.or(Some(i));
            }
            // Every untried target is marked down (a total outage): try them anyway, once each.
            any_untried.and_then(|i| self.address_of(i, client_port).map(|addr| (i, addr)))
        }
    }

    #[cfg(test)]
    mod target_set_tests {
        use super::*;
        use crate::config::UdpConfig;

        fn cfg(targets: &[&str]) -> UdpConfig {
            UdpConfig {
                targets: targets.iter().map(|t| (*t).to_owned()).collect(),
                ..UdpConfig::default()
            }
        }

        #[test]
        fn round_robin_walks_the_targets_in_order() {
            let set = TargetSet::new(&cfg(&["a:53", "b:53", "c:53"]));
            let picks: Vec<_> = (0..6).map(|_| set.pick(Some(53)).unwrap().0).collect();
            assert_eq!(picks, vec![0, 1, 2, 0, 1, 2]);
        }

        #[test]
        fn random_picks_stay_within_the_targets() {
            let set = TargetSet::new(&UdpConfig {
                targets: cfg(&["a:53", "b:53"]).targets,
                strategy: Some("random".to_owned()),
                ..UdpConfig::default()
            });
            for _ in 0..100 {
                assert!(set.pick(Some(53)).is_some());
            }
        }

        #[test]
        fn a_down_target_is_passed_over_while_another_is_up() {
            let set = TargetSet::new(&cfg(&["a:53", "b:53"]));
            set.mark_down(0);
            for _ in 0..5 {
                assert_eq!(set.pick(Some(53)).unwrap().0, 1, "the up target is picked");
            }
        }

        #[test]
        fn a_total_outage_still_picks_so_the_site_can_recover() {
            let set = TargetSet::new(&cfg(&["a:53"]));
            set.mark_down(0);
            assert!(set.pick(Some(53)).is_some(), "no up target: pick anyway");
        }

        #[test]
        fn a_retry_never_revisits_a_target() {
            let set = TargetSet::new(&cfg(&["a:53", "b:53", "c:53"]));
            let mut tried = vec![false; 3];
            tried[1] = true;
            let (first, _) = set.pick_untried(&tried, Some(53)).unwrap();
            assert_ne!(first, 1);
            tried[first] = true;
            let (second, _) = set.pick_untried(&tried, Some(53)).unwrap();
            assert_ne!(second, 1);
            assert_ne!(second, first);
            tried[second] = true;
            assert!(
                set.pick_untried(&tried, Some(53)).is_none(),
                "all tried: the retry stops"
            );
        }

        #[test]
        fn a_retry_takes_a_down_target_only_when_no_up_one_is_left() {
            let set = TargetSet::new(&cfg(&["a:53", "b:53"]));
            set.mark_down(1);
            let mut tried = vec![false; 2];
            tried[0] = true;
            let (next, _) = set.pick_untried(&tried, Some(53)).unwrap();
            assert_eq!(next, 1, "the only untried one, even though it is down");
        }

        #[test]
        fn a_bare_host_target_takes_the_port_the_client_sent_to() {
            let set = TargetSet::new(&cfg(&["dns"]));
            let (_, addr) = set.pick(Some(5353)).unwrap();
            assert_eq!(addr, "dns:5353");
        }
    }
}

#[cfg(feature = "udp")]
pub(crate) use pinned::TargetSet;
