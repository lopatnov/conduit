//! The sessions of a `udp` site (issue #757): one entry per client `IP:port`, each holding the sender of the
//! queue its relay task drains, plus the site's session caps.
//!
//! A session is created on the first datagram of a client `IP:port` and ends when its relay task retires it:
//! quiet for `idleTimeoutSecs`, its `responsesPerPacket` account settled, or the site shutting down. The caps
//! (`maxConnections`, `maxConnectionsPerIp`) are checked at creation, before any upstream is chosen, and a
//! datagram from a session over them is dropped at once (nginx `limit_conn`; not queued, as HAProxy `maxconn`
//! does, because a queue hides overload and holds sockets).

use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio::sync::mpsc;

use crate::throttle::Throttle;

/// Datagrams a session's queue holds while its relay task is busy: a client datagram over it is dropped
/// (at-most-once — a proxy never queues what it cannot send).
pub const QUEUE_CAPACITY: usize = 8;

/// Why a session was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `maxConnections` sessions are open on the site.
    SiteFull,
    /// `maxConnectionsPerIp` sessions are open from this client.
    ClientFull,
}

/// The key the per-client count is kept under: an IPv4 address as it is, an IPv4-mapped IPv6 address as the IPv4
/// address it carries, any other IPv6 address as its /64 (one /64 is one subscriber's whole network, so counting single
/// /128 addresses would let one client open as many sessions as it has addresses).
pub fn client_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let mut octets = v6.octets();
            octets[8..].fill(0);
            IpAddr::V6(Ipv6Addr::from(octets))
        }
        v4 => v4,
    }
}

/// The open sessions of a site: the total, and (only when a per-client cap is set) the count of each client.
#[derive(Default)]
struct Counts {
    open: usize,
    per_ip: std::collections::HashMap<IpAddr, usize>,
}

/// The caps and the open counts of one site.
pub struct Limits {
    max_connections: Option<usize>,
    max_per_ip: Option<usize>,
    // One lock for both counts, so that a refusal never leaves a slot reserved for a moment (a refused session
    // must not make a legitimate one look over the cap). Sessions are created at a human rate, not per datagram.
    counts: Mutex<Counts>,
    /// Decides which refusals are logged: one line per interval, so a flood does not become a flood of log lines.
    throttle: Throttle,
}

impl Limits {
    pub fn new(max_connections: Option<u32>, max_per_ip: Option<u32>) -> Arc<Self> {
        Arc::new(Self {
            max_connections: max_connections.map(|n| n as usize),
            max_per_ip: max_per_ip.map(|n| n as usize),
            counts: Mutex::new(Counts::default()),
            throttle: Throttle::default(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Counts> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Admit a session for `client`, or say why not.
    pub fn admit(self: &Arc<Self>, client: IpAddr) -> Result<Permit, Refusal> {
        let mut counts = self.lock();
        if self.max_connections.is_some_and(|max| counts.open >= max) {
            return Err(Refusal::SiteFull);
        }
        let key = client_key(client);
        if let Some(max) = self.max_per_ip {
            let count = counts.per_ip.entry(key).or_insert(0);
            if *count >= max {
                // `or_insert(0)` made an empty entry for a client that has no session: take it back out.
                if *count == 0 {
                    counts.per_ip.remove(&key);
                }
                return Err(Refusal::ClientFull);
            }
            *count += 1;
        }
        counts.open += 1;
        Ok(Permit {
            limits: Arc::clone(self),
            key: self.max_per_ip.map(|_| key),
        })
    }

    /// Sessions open on the site now.
    pub fn open(&self) -> usize {
        self.lock().open
    }

    /// Count a refusal; `Some(n)` when it is time to log (`n` refusals since the last logged one).
    pub fn note_refusal(&self) -> Option<u64> {
        self.throttle.note()
    }
}

/// An admitted session. Dropping it frees the slot.
pub struct Permit {
    limits: Arc<Limits>,
    key: Option<IpAddr>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut counts = self.limits.lock();
        if let Some(key) = self.key {
            if let Some(count) = counts.per_ip.get_mut(&key) {
                *count -= 1;
                if *count == 0 {
                    counts.per_ip.remove(&key);
                }
            }
        }
        counts.open -= 1;
    }
}

/// The live state of one session, shared by its relay task and the site's listen loop.
pub struct SessionState {
    /// Milliseconds after the table's epoch of the last datagram in either direction: the quiet clock the idle
    /// timeout reads. Both ends of the session update it.
    pub last_activity_ms: AtomicU64,
    /// The pinned upstream target as written, for the logs.
    pub target: String,
}

impl SessionState {
    /// Milliseconds the session has been quiet, in both directions.
    pub fn quiet_ms(&self, epoch: Instant) -> u64 {
        (epoch.elapsed().as_millis() as u64)
            .saturating_sub(self.last_activity_ms.load(Ordering::Relaxed))
    }

    /// Note activity in either direction, now. `fetch_max`, not `store`: ingress and the relay task may
    /// sample a moment apart and store out of order, and a stale store would move the quiet clock backward
    /// and retire a session that has only just been active.
    pub fn touch(&self, epoch: Instant) {
        self.last_activity_ms
            .fetch_max(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

/// The handle a listen loop holds to reach a live session: the sender of its queue.
pub struct SessionHandle {
    pub tx: mpsc::Sender<Vec<u8>>,
    pub state: Arc<SessionState>,
}

/// What a created session hands its relay task: the queue receiver it drains, the sender the listen
/// loop puts the creating datagram into (the first one the session relays), the permit that keeps the cap
/// counts while the session lives, and the shared state.
pub struct NewSession {
    pub tx: mpsc::Sender<Vec<u8>>,
    pub rx: mpsc::Receiver<Vec<u8>>,
    pub permit: Permit,
    pub state: Arc<SessionState>,
}

/// The sessions of one site, by client address.
pub struct SessionTable {
    map: DashMap<std::net::SocketAddr, SessionHandle>,
    limits: Arc<Limits>,
    /// The instant the table's millisecond clock is measured from.
    epoch: Instant,
}

impl SessionTable {
    pub fn new(limits: Arc<Limits>) -> Arc<Self> {
        Arc::new(Self {
            map: DashMap::new(),
            limits,
            epoch: Instant::now(),
        })
    }

    /// The instant the table's millisecond clock is measured from.
    pub fn epoch(&self) -> Instant {
        self.epoch
    }

    /// The handle of a live session, if there is one.
    pub fn get(&self, client: std::net::SocketAddr) -> Option<SessionHandle> {
        self.map.get(&client).map(|e| SessionHandle {
            tx: e.tx.clone(),
            state: Arc::clone(&e.state),
        })
    }

    /// The handle of a live session, or a new one for `client` — atomically, so two first datagrams of the
    /// same client can never build two sessions (the map's `entry` decides once; a caller that lost the race
    /// rides the winner). Returns the handle plus, when this call created the session, the parts its relay
    /// task needs; or why the caps refuse a new session.
    pub fn get_or_create(
        &self,
        client: std::net::SocketAddr,
        target: String,
    ) -> Result<(SessionHandle, Option<NewSession>), Refusal> {
        match self.map.entry(client) {
            Entry::Occupied(e) => Ok((
                SessionHandle {
                    tx: e.get().tx.clone(),
                    state: Arc::clone(&e.get().state),
                },
                None,
            )),
            Entry::Vacant(e) => {
                let permit = self.limits.admit(client.ip())?;
                let state = Arc::new(SessionState {
                    last_activity_ms: AtomicU64::new(self.epoch.elapsed().as_millis() as u64),
                    target,
                });
                let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
                e.insert(SessionHandle {
                    tx: tx.clone(),
                    state: Arc::clone(&state),
                });
                Ok((
                    SessionHandle {
                        tx: tx.clone(),
                        state: Arc::clone(&state),
                    },
                    Some(NewSession {
                        tx,
                        rx,
                        permit,
                        state,
                    }),
                ))
            }
        }
    }

    /// End the session of `client` (its relay task is the only caller).
    pub fn remove(&self, client: std::net::SocketAddr) {
        self.map.remove(&client);
    }

    /// Sessions open on the site now.
    pub fn open(&self) -> usize {
        self.map.len()
    }

    /// The caps' view of the same number (tests).
    pub fn limits(&self) -> &Arc<Limits> {
        &self.limits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_session_is_created_once_and_removed_once() {
        let table = SessionTable::new(Limits::new(None, None));
        let session = table
            .get_or_create(addr("192.0.2.1:5000"), "dns:53".to_owned())
            .unwrap()
            .1
            .unwrap();
        assert_eq!(table.open(), 1);
        assert!(table.get(addr("192.0.2.1:5000")).is_some());
        table.remove(addr("192.0.2.1:5000"));
        assert_eq!(table.open(), 0);
        assert!(table.get(addr("192.0.2.1:5000")).is_none());
        drop(session);
    }

    #[test]
    fn a_second_client_is_its_own_session() {
        let table = SessionTable::new(Limits::new(None, None));
        let _first = table
            .get_or_create(addr("192.0.2.1:5000"), "dns:53".to_owned())
            .unwrap()
            .1
            .unwrap();
        let _second = table
            .get_or_create(addr("192.0.2.1:5001"), "dns:53".to_owned())
            .unwrap()
            .1
            .unwrap();
        assert_eq!(table.open(), 2, "one session per client port");
    }

    #[test]
    fn a_second_admission_of_one_client_rides_the_first_session() {
        let table = SessionTable::new(Limits::new(None, None));
        let (first, created) = table
            .get_or_create(addr("192.0.2.1:5000"), "dns:53".to_owned())
            .unwrap();
        assert!(created.is_some(), "the first admission creates the session");
        let (second, second_created) = table
            .get_or_create(addr("192.0.2.1:5000"), "dns:53".to_owned())
            .unwrap();
        assert!(
            second_created.is_none(),
            "the second admission rides the first instead of building a session"
        );
        assert!(
            Arc::ptr_eq(&first.state, &second.state),
            "both admissions hold the same session"
        );
        assert_eq!(table.open(), 1, "one map entry, not two");
    }

    #[test]
    fn concurrent_first_admissions_of_one_client_build_one_session() {
        // The race the single `entry()` decision exists for: many threads admitting the same client
        // together must yield one map entry, and exactly one of them may spawn the relay task.
        let table = Arc::new(SessionTable::new(Limits::new(None, None)));
        let creations = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        table
                            .get_or_create(addr("192.0.2.1:5000"), "dns:53".to_owned())
                            .unwrap()
                            .1
                            .is_some()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            creations.iter().filter(|c| **c).count(),
            1,
            "exactly one admission may create the session: {creations:?}"
        );
        assert_eq!(table.open(), 1, "one map entry, not eight");
    }

    #[test]
    fn the_site_cap_refuses_the_session_over_it_and_frees_on_drop() {
        let table = SessionTable::new(Limits::new(Some(1), None));
        let session = table
            .get_or_create(addr("192.0.2.1:5000"), "dns:53".to_owned())
            .unwrap()
            .1
            .unwrap();
        assert!(matches!(
            table.get_or_create(addr("192.0.2.2:5000"), "dns:53".to_owned()),
            Err(Refusal::SiteFull)
        ));
        assert_eq!(table.limits().open(), 1, "a refused session holds no slot");
        drop(session);
        assert!(
            table
                .get_or_create(addr("192.0.2.2:5000"), "dns:53".to_owned())
                .is_ok(),
            "an ended session frees its slot"
        );
    }

    #[test]
    fn the_per_client_cap_is_per_address_network_and_frees_on_drop() {
        let table = SessionTable::new(Limits::new(None, Some(1)));
        let session = table
            .get_or_create(addr("192.0.2.1:5000"), "dns:53".to_owned())
            .unwrap()
            .1
            .unwrap();
        assert!(matches!(
            table.get_or_create(addr("192.0.2.1:5001"), "dns:53".to_owned()),
            Err(Refusal::ClientFull)
        ));
        let _other = table
            .get_or_create(addr("192.0.2.2:5000"), "dns:53".to_owned())
            .expect("another client is not affected");
        drop(session);
        assert!(
            table
                .get_or_create(addr("192.0.2.1:5002"), "dns:53".to_owned())
                .is_ok(),
            "an ended session frees its slot"
        );
    }

    #[test]
    fn ipv6_clients_are_counted_per_64_and_mapped_addresses_as_ipv4() {
        assert_eq!(
            client_key("2001:db8:1:2:aaaa:bbbb:cccc:dddd".parse().unwrap()),
            "2001:db8:1:2::".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_key("::ffff:192.0.2.7".parse().unwrap()),
            "192.0.2.7".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn the_quiet_clock_reads_both_directions() {
        let table = SessionTable::new(Limits::new(None, None));
        let session = table
            .get_or_create(addr("192.0.2.1:5000"), "dns:53".to_owned())
            .unwrap()
            .1
            .unwrap();
        let state = session.state;
        assert!(state.quiet_ms(table.epoch()) < 100);
        state.touch(table.epoch());
        assert!(
            state.quiet_ms(table.epoch()) < 100,
            "a touch resets the clock"
        );
    }
}
