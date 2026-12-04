//! The UDP datagram proxy — relays datagrams between a client port and the pinned upstream of its session.
//!
//! Implements Pingora's [`BackgroundService`]: Pingora 0.9 has no UDP listener, so the sockets are bound by
//! the server builder (synchronously, so a busy or unbindable port fails the start-up like a TCP one) and the
//! service drives one task per port. Per session — one client `IP:port` — the relay task owns a connected
//! upstream socket and both directions:
//!
//! - the listen loop hands each client datagram to its session's queue (dropped, never queued up, when the
//!   session's relay task falls behind — delivery is at-most-once);
//! - the relay task sends the queued datagrams to the pinned target, and relays every upstream datagram back
//!   to the client **from the listening socket** (the client's NAT expects the site's port as the source).
//!
//! A transport error on the pinned target (an ICMP refuse or reset) re-homes the session onto the next target:
//! the remaining ones are tried once each per datagram — a bounded retry, never a retransmission storm. The
//! datagram that is in hand when the send fails is retried on the next target; one already lost upstream cannot
//! be attributed to the error and is not re-sent.
//!
//! ```yaml
//! sites:
//!   - port: 53
//!     udp:
//!       targets: ["dns-primary:53", "dns-secondary:53"]
//!       strategy: round-robin     # optional; default
//!       idleTimeoutSecs: 20       # optional; default 20, 0 = never
//!       maxConnections: 1000      # optional; none by default
//!       maxConnectionsPerIp: 100  # optional; none by default
//!       responsesPerPacket: 0     # optional; default 0 = never end a session early
//!       rateLimitPerIp:           # optional; datagrams per client address per window
//!         limit: 100
//!         windowSecs: 1
//! ```

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::config::UdpConfig;
use crate::proxy_protocol::{parse_datagram, Header, ProxyPolicy};
use crate::ratelimit::IpRateLimiter;
use crate::relay::{relay, Downlink};
use crate::session::{Limits, SessionTable};
use crate::target::TargetSet;
use async_trait::async_trait;
use pingora_core::server::ShutdownWatch;
use pingora_core::services::background::BackgroundService;
use tokio::net::UdpSocket;

/// The longest datagram received or sent, in bytes: the whole IPv4 datagram limit. A longer one (an IPv6
/// jumbogram) does not fit and is counted as oversized.
pub const MAX_DATAGRAM: usize = 65535;

/// How often the per-IP rate-limit buckets are swept for clients that went away.
const RATE_LIMIT_SWEEP: Duration = Duration::from_secs(60);

// ── Counters ───────────────────────────────────────────────────────────────────────────────────────────────

/// What one port counted since it started (the log lines and the tests read these; a metrics surface is a
/// follow-up — the HTTP counters live in `conduit-metrics`).
#[derive(Default)]
pub struct Counters {
    pub received: AtomicU64,
    pub relayed_to_upstream: AtomicU64,
    pub relayed_to_client: AtomicU64,
    /// Datagrams dropped because they did not fit [`MAX_DATAGRAM`] (an IPv6 jumbogram).
    pub oversized: AtomicU64,
    /// Datagrams dropped by the PROXY protocol policy: not from a trusted source, or carrying no valid header.
    pub proxy_dropped: AtomicU64,
    /// Datagrams dropped by `rateLimitPerIp`.
    pub rate_dropped: AtomicU64,
    /// Sessions the caps refused (`maxConnections`, `maxConnectionsPerIp`).
    pub cap_refused: AtomicU64,
    /// Client datagrams dropped because their session's queue was full (the relay task fell behind).
    pub queue_dropped: AtomicU64,
    /// Upstream transport errors (an ICMP refuse or reset counts as one).
    pub upstream_errors: AtomicU64,
    /// Sessions re-homed onto another target after an upstream error.
    pub rehomes: AtomicU64,
}

impl Counters {
    /// Snapshot of every counter, in declaration order (tests).
    #[cfg(test)]
    fn snapshot(&self) -> Vec<u64> {
        vec![
            self.received.load(Ordering::Relaxed),
            self.relayed_to_upstream.load(Ordering::Relaxed),
            self.relayed_to_client.load(Ordering::Relaxed),
            self.oversized.load(Ordering::Relaxed),
            self.proxy_dropped.load(Ordering::Relaxed),
            self.rate_dropped.load(Ordering::Relaxed),
            self.cap_refused.load(Ordering::Relaxed),
            self.queue_dropped.load(Ordering::Relaxed),
            self.upstream_errors.load(Ordering::Relaxed),
            self.rehomes.load(Ordering::Relaxed),
        ]
    }
}

// ── The per-port spec ──────────────────────────────────────────────────────

/// The state of one site that all the ports of its claim share: the session caps and the per-IP rate
/// limiter are site-wide, so a range of ports does not multiply them, and the targets are shared so the
/// round-robin sequence and the down marks are site-wide too. The session table itself is *not* shared:
/// a client that sends to two ports of a range is two sessions, each pinned to its own port's target.
pub struct SiteShared {
    pub limits: Arc<Limits>,
    pub(crate) targets: Arc<TargetSet>,
    pub rate_limit: Option<Arc<IpRateLimiter>>,
}

impl SiteShared {
    pub fn new(cfg: &UdpConfig) -> Self {
        Self {
            limits: Limits::new(cfg.max_connections, cfg.max_connections_per_ip),
            targets: Arc::new(TargetSet::new(cfg)),
            rate_limit: cfg
                .rate_limit_per_ip
                .as_ref()
                .map(|rl| Arc::new(IpRateLimiter::new(rl))),
        }
    }
}

/// Everything one listening port's loops need: the parsed config, the session table, the rate limiter and
/// the counters. Built once, when the proxy is bound.
pub struct PortSpec {
    /// The UDP port this spec serves.
    pub port: u16,
    /// The site's index, for the log lines.
    pub site: usize,
    pub(crate) targets: Arc<TargetSet>,
    /// The idle timeout, resolved (`None` = never retire a quiet session).
    pub(crate) idle: Option<Duration>,
    /// Upstream datagrams expected per client datagram; `0` = never end a session early.
    pub(crate) responses_per_packet: u32,
    rate_limit: Option<Arc<IpRateLimiter>>,
    /// The PROXY protocol policy of the site (`None` = plain datagrams).
    proxy_policy: Option<ProxyPolicy>,
    /// The transport crypto of the port (DTLS termination; `None` = plaintext datagrams).
    pub crypto: Option<Arc<dyn crate::crypto::PortCrypto>>,
    pub sessions: Arc<SessionTable>,
    pub counters: Counters,
}

impl PortSpec {
    pub fn new(
        site: usize,
        port: u16,
        cfg: &UdpConfig,
        proxy_policy: Option<ProxyPolicy>,
        crypto: Option<Arc<dyn crate::crypto::PortCrypto>>,
    ) -> Self {
        Self::with_shared(site, port, cfg, proxy_policy, crypto, &SiteShared::new(cfg))
    }

    /// Build a spec that shares the site's session caps, rate limiter and targets. A site that claims a
    /// range of ports must keep its `maxConnections`, `maxConnectionsPerIp` and `rateLimitPerIp` site-wide:
    /// building a fresh limiter per port would multiply every cap by the number of ports in the range. The
    /// session table itself is per port: the client behind a range (or behind a NAT) speaks to each port as
    /// its own session, and a datagram sent to port 5001 must not ride the relay pinned to port 5000.
    pub fn with_shared(
        site: usize,
        port: u16,
        cfg: &UdpConfig,
        proxy_policy: Option<ProxyPolicy>,
        crypto: Option<Arc<dyn crate::crypto::PortCrypto>>,
        shared: &SiteShared,
    ) -> Self {
        Self {
            port,
            site,
            targets: Arc::clone(&shared.targets),
            idle: cfg.idle_timeout(),
            responses_per_packet: cfg.responses_per_packet.unwrap_or(0),
            rate_limit: shared.rate_limit.clone(),
            proxy_policy,
            crypto,
            sessions: SessionTable::new(Arc::clone(&shared.limits)),
            counters: Counters::default(),
        }
    }

    /// The client address and payload a received (and, on a DTLS port, already decrypted) datagram carries, or
    /// `None` when the PROXY protocol policy drops it: a datagram from an address that is not a trusted source,
    /// or one that carries no valid header (the header is required on every datagram). A `LOCAL` header is a
    /// health check of the load balancer itself and keeps the address of the socket; a `PROXY` one replaces the
    /// address of the socket with the client it names — for the session key, the caps and the rate limit alike,
    /// while the replies still go to the wire peer the datagram arrived from (the balancer's NAT drops a reply
    /// that does not ride the 5-tuple it opened). On a DTLS port the peer is the client itself, so a header
    /// inside the decrypted payload trusts the DTLS peer.
    fn ingress<'a>(&self, datagram: &'a [u8], peer: SocketAddr) -> Option<(SocketAddr, &'a [u8])> {
        let Some(policy) = &self.proxy_policy else {
            return Some((peer, datagram));
        };
        if !policy.trusts(&peer.ip()) {
            self.counters.proxy_dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let parsed = match parse_datagram(datagram, policy.max_header_bytes) {
            Ok(parsed) => parsed,
            Err(_) => {
                self.counters.proxy_dropped.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        let client = match parsed.header {
            Header::Local => peer,
            Header::Proxy { source, .. } => source,
        };
        Some((client, parsed.payload))
    }
}

// ── The service ────────────────────────────────────────────────────────────

/// One bound port and its spec. The socket is bound by the builder (synchronously, fail-fast) and turned
/// into a tokio socket when the service starts, inside the runtime.
pub struct PortBinding {
    pub std_socket: std::net::UdpSocket,
    pub spec: Arc<PortSpec>,
}

/// The UDP proxy of every `udp` site of the config: one task per bound port.
pub struct UdpProxyService {
    ports: Vec<PortBinding>,
}

impl UdpProxyService {
    pub fn new(ports: Vec<PortBinding>) -> Self {
        Self { ports }
    }
}

#[async_trait]
impl BackgroundService for UdpProxyService {
    async fn start(&self, shutdown: ShutdownWatch) {
        let mut joins = Vec::with_capacity(self.ports.len());
        for binding in &self.ports {
            let socket = match binding.std_socket.try_clone() {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(
                        port = binding.spec.port,
                        error = %e,
                        "UDP proxy: cannot duplicate the bound socket — the port will not be served"
                    );
                    continue;
                }
            };
            if let Err(e) = socket.set_nonblocking(true) {
                tracing::error!(
                    port = binding.spec.port,
                    error = %e,
                    "UDP proxy: cannot set the socket non-blocking — the port will not be served"
                );
                continue;
            }
            let socket = match UdpSocket::from_std(socket) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(
                        port = binding.spec.port,
                        error = %e,
                        "UDP proxy: cannot register the socket with the runtime — the port will not be served"
                    );
                    continue;
                }
            };
            joins.push(tokio::spawn(listen_loop(
                Arc::new(socket),
                Arc::clone(&binding.spec),
                shutdown.clone(),
            )));
        }
        joins.push(tokio::spawn(sweeper(
            unique_sweepables(&self.ports),
            shutdown.clone(),
        )));
        for join in joins {
            let _ = join.await;
        }
    }
}

/// What the periodic sweep walks: every distinct rate limiter, and every DTLS terminator with the idle
/// timeout of the site that built it.
type Sweepables = (
    Vec<Arc<IpRateLimiter>>,
    Vec<(Arc<dyn crate::crypto::PortCrypto>, Option<Duration>)>,
);

/// The rate limiters and DTLS terminators of all the ports, one entry per distinct instance: the ports
/// of a site share theirs, and sweeping them from every port's loop would walk the same tables once
/// per port.
fn unique_sweepables(ports: &[PortBinding]) -> Sweepables {
    let mut rate_limits: Vec<Arc<IpRateLimiter>> = Vec::new();
    let mut cryptos: Vec<(Arc<dyn crate::crypto::PortCrypto>, Option<Duration>)> = Vec::new();
    for binding in ports {
        if let Some(rate_limit) = &binding.spec.rate_limit {
            if !rate_limits.iter().any(|r| Arc::ptr_eq(r, rate_limit)) {
                rate_limits.push(Arc::clone(rate_limit));
            }
        }
        if let Some(crypto) = &binding.spec.crypto {
            if !cryptos.iter().any(|(c, _)| Arc::ptr_eq(c, crypto)) {
                cryptos.push((Arc::clone(crypto), binding.spec.idle));
            }
        }
    }
    (rate_limits, cryptos)
}

/// The periodic sweep, one task for the whole service: stale rate-limit buckets and idle DTLS engines.
async fn sweeper((rate_limits, cryptos): Sweepables, mut shutdown: ShutdownWatch) {
    let mut tick = tokio::time::interval(RATE_LIMIT_SWEEP);
    tick.tick().await; // the first tick completes at once; sweep on the schedule, not at start
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tick.tick() => {
                for rate_limit in &rate_limits {
                    rate_limit.sweep();
                }
                for (crypto, idle) in &cryptos {
                    // A dead peer's DTLS engine must not live forever: the site's idle timeout (`0`
                    // = never — the operator chose to keep quiet sessions, engines included). The
                    // engines that never finished a handshake are not covered by that promise: they
                    // are half-open addresses, not sessions, and the terminator drops them on its
                    // own short clock so a forged-ClientHello flood cannot pin the table.
                    crypto.sweep(*idle);
                }
            }
        }
    }
}

// ── The listen loop (one per port) ─────────────────────────────────────────

async fn listen_loop(listen: Arc<UdpSocket>, spec: Arc<PortSpec>, mut shutdown: ShutdownWatch) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            r = listen.recv_from(&mut buf) => match r {
                Ok((n, peer)) => {
                    spec.counters.received.fetch_add(1, Ordering::Relaxed);
                    if n >= MAX_DATAGRAM {
                        // A full buffer is a datagram longer than any legal one (an IPv6 jumbogram): it was
                        // truncated by the receive, so its content is not the datagram the client sent.
                        spec.counters.oversized.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    // The transport crypto decrypts first (the payload it yields may carry a PROXY
                    // protocol header, which ingress parses next), and its handshake or control
                    // datagrams go straight back to the peer. One datagram may carry several DTLS
                    // application records: each record is a message of the framed protocol behind
                    // the proxy, so each is delivered to its session as its own datagram.
                    match &spec.crypto {
                        Some(crypto) => {
                            let feed = crypto.decrypt(peer, &buf[..n]);
                            for out in &feed.to_peer {
                                let _ = listen.send_to(out, peer).await;
                            }
                            if feed.records.is_empty() {
                                continue;
                            }
                            let downlink = Downlink::Crypto {
                                wire: peer,
                                crypto: Arc::clone(crypto),
                            };
                            for record in &feed.records {
                                if let Some((client, payload)) = spec.ingress(record, peer) {
                                    deliver(&listen, &spec, client, payload, &downlink, &shutdown)
                                        .await;
                                }
                            }
                        }
                        None => {
                            // One copy per delivered datagram: the queue's item is built from the receive
                            // buffer after ingress, so a datagram the policy drops is not even copied.
                            let downlink = Downlink::Plain { wire: peer };
                            if let Some((client, payload)) = spec.ingress(&buf[..n], peer) {
                                deliver(&listen, &spec, client, payload, &downlink, &shutdown)
                                    .await;
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(port = spec.port, error = %e, "UDP proxy: receive failed");
                }
            },
        }
    }
}

/// Hand one client datagram to its session: to the live session's queue, or to a new one (if the caps admit
/// it). A datagram that cannot be handed off is dropped — delivery is at-most-once.
async fn deliver(
    listen: &Arc<UdpSocket>,
    spec: &Arc<PortSpec>,
    client: SocketAddr,
    payload: &[u8],
    downlink: &Downlink,
    shutdown: &ShutdownWatch,
) {
    // The per-client datagram limit comes before everything: a flood must not even reach the session table.
    if let Some(rate_limit) = &spec.rate_limit {
        match rate_limit.admit(client.ip()) {
            crate::ratelimit::Admit::Allowed => {}
            crate::ratelimit::Admit::Limited => {
                spec.counters.rate_dropped.fetch_add(1, Ordering::Relaxed);
                if let Some(n) = rate_limit.note_drop() {
                    tracing::warn!(
                        port = spec.port,
                        client = %client.ip(),
                        dropped = n,
                        "UDP proxy: datagrams dropped by rateLimitPerIp"
                    );
                }
                return;
            }
            crate::ratelimit::Admit::TableFull => {
                spec.counters.rate_dropped.fetch_add(1, Ordering::Relaxed);
                if let Some(n) = rate_limit.note_table_full() {
                    tracing::warn!(
                        port = spec.port,
                        buckets = crate::ratelimit::MAX_BUCKETS,
                        dropped = n,
                        "UDP proxy: the rate-limit table is full — unseen clients are dropped until the sweep"
                    );
                }
                return;
            }
        }
    }
    if let Some(handle) = spec.sessions.get(client) {
        handle.state.touch(spec.sessions.epoch());
        if handle.tx.try_send(payload.to_vec()).is_err() {
            spec.counters.queue_dropped.fetch_add(1, Ordering::Relaxed);
        }
        return;
    }
    // A new session: pin a target now, and let the relay task connect to it. `get_or_create` decides
    // once — a second first datagram of the same client (a retransmit racing the first, were the
    // receive loop ever sharded) rides the session it finds instead of building a second one.
    let Some((target_idx, target_addr)) = spec.targets.pick(Some(spec.port)) else {
        tracing::warn!(port = spec.port, "UDP proxy: no target to pin a session to");
        return;
    };
    match spec
        .sessions
        .get_or_create(client, spec.targets.targets[target_idx].raw.clone())
    {
        Ok((handle, created)) => match created {
            Some(session) => {
                // The datagram that created the session is the first one it relays: into the queue the
                // relay task drains, before the task is spawned. The queue is empty at birth, so this
                // cannot fail for capacity — only if the site is shutting down (the task never reads).
                if session.tx.try_send(payload.to_vec()).is_err() {
                    spec.counters.queue_dropped.fetch_add(1, Ordering::Relaxed);
                }
                tokio::spawn(relay(
                    Arc::clone(listen),
                    Arc::clone(spec),
                    client,
                    downlink.clone(),
                    session.rx,
                    session.permit,
                    session.state,
                    target_idx,
                    target_addr,
                    shutdown.clone(),
                ));
            }
            None => {
                handle.state.touch(spec.sessions.epoch());
                if handle.tx.try_send(payload.to_vec()).is_err() {
                    spec.counters.queue_dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        },
        Err(refusal) => {
            spec.counters.cap_refused.fetch_add(1, Ordering::Relaxed);
            if let Some(n) = spec.sessions.limits().note_refusal() {
                tracing::warn!(
                    port = spec.port,
                    client = %client.ip(),
                    refused = n,
                    reason = ?refusal,
                    "UDP proxy: sessions refused by maxConnections or maxConnectionsPerIp"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(targets: &[&str]) -> UdpConfig {
        UdpConfig {
            targets: targets.iter().map(|t| (*t).to_owned()).collect(),
            ..UdpConfig::default()
        }
    }

    #[test]
    fn the_counters_snapshot_in_declaration_order() {
        let spec = PortSpec::new(0, 53, &cfg(&["a:53"]), None, None);
        spec.counters.received.fetch_add(2, Ordering::Relaxed);
        spec.counters.oversized.fetch_add(1, Ordering::Relaxed);
        spec.counters.proxy_dropped.fetch_add(3, Ordering::Relaxed);
        assert_eq!(spec.counters.snapshot(), vec![2, 0, 0, 1, 3, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn the_plain_path_keeps_the_client_and_the_whole_datagram() {
        let spec = PortSpec::new(0, 53, &cfg(&["a:53"]), None, None);
        let peer: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let datagram = b"hello";
        let (client, payload) = spec.ingress(datagram, peer).unwrap();
        assert_eq!(client, peer);
        assert_eq!(payload, datagram.as_slice());
    }

    #[test]
    fn a_header_from_a_trusted_load_balancer_replaces_the_client_address() {
        let policy = ProxyPolicy::new(vec!["10.0.0.0/8".to_owned()], 4096);
        let spec = PortSpec::new(0, 53, &cfg(&["a:53"]), Some(policy), None);
        // The load balancer (10.0.0.5) sends a datagram that claims the client is 192.0.2.1:5000.
        let mut body = Vec::new();
        body.extend_from_slice(&[192, 0, 2, 1]);
        body.extend_from_slice(&[10, 0, 0, 5]);
        body.extend_from_slice(&5000u16.to_be_bytes());
        body.extend_from_slice(&53u16.to_be_bytes());
        let mut datagram = crate::proxy_protocol::V2_SIGNATURE.to_vec();
        datagram.push(0x21); // PROXY
        datagram.push(0x12); // INET + DGRAM
        datagram.extend_from_slice(&(body.len() as u16).to_be_bytes());
        datagram.extend_from_slice(&body);
        datagram.extend_from_slice(b"payload");
        let peer: SocketAddr = "10.0.0.5:40000".parse().unwrap();
        let (client, payload) = spec.ingress(&datagram, peer).unwrap();
        assert_eq!(client.ip().to_string(), "192.0.2.1");
        assert_eq!(client.port(), 5000);
        assert_eq!(payload, b"payload");
    }

    #[test]
    fn a_datagram_from_an_untrusted_source_or_without_a_header_is_dropped() {
        let policy = ProxyPolicy::new(vec!["10.0.0.0/8".to_owned()], 4096);
        let spec = PortSpec::new(0, 53, &cfg(&["a:53"]), Some(policy), None);
        let peer: SocketAddr = "192.0.2.1:40000".parse().unwrap();
        assert!(
            spec.ingress(b"plain datagram", peer).is_none(),
            "an untrusted source is not believed"
        );
        let lb: SocketAddr = "10.0.0.5:40000".parse().unwrap();
        assert!(
            spec.ingress(b"no header", lb).is_none(),
            "a trusted source still has to carry the header"
        );
        assert_eq!(spec.counters.proxy_dropped.load(Ordering::Relaxed), 2);
    }
}
