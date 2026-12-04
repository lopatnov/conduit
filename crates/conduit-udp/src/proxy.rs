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
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::config::UdpConfig;
use crate::proxy_protocol::{parse_datagram, Header, ProxyPolicy};
use crate::ratelimit::IpRateLimiter;
use crate::session::{Limits, SessionTable};
use crate::target::Target;
use async_trait::async_trait;
use pingora_core::server::ShutdownWatch;
use pingora_core::services::background::BackgroundService;
use tokio::net::UdpSocket;

/// The longest datagram received or sent, in bytes: the whole IPv4 datagram limit. A longer one (an IPv6
/// jumbogram) does not fit and is counted as oversized.
pub const MAX_DATAGRAM: usize = 65535;

/// How long a target that failed is passed over while another one is available (the TCP proxy's `DOWN_FOR`,
/// issue #725): a dead target must not cost a failed send per session.
const DOWN_FOR: Duration = Duration::from_secs(5);

/// How often the per-IP rate-limit buckets are swept for clients that went away.
const RATE_LIMIT_SWEEP: Duration = Duration::from_secs(60);

/// Upstream datagrams a relay task drains per wake before it looks at the other directions again, so one
/// fast upstream cannot starve the rest of the site.
const DRAIN_PER_WAKE: usize = 16;

// ── Targets ────────────────────────────────────────────────────────────────

/// One upstream target: parsed once, when the proxy is built (a datagram must not re-read the form).
struct TargetSpec {
    /// The target as written, which the log lines name.
    raw: String,
    kind: TargetKind,
}

enum TargetKind {
    /// `host:port` — send to the text as it is written. An unparsable text is kept verbatim too: a validated
    /// config never holds one (`validate_udp` refuses what would not work), and refusing to send at all would
    /// turn a typo noticed in the logs into a site that serves nothing.
    Verbatim,
    /// A bare host on a port-range site, normalized by [`Target::parse`] (an IPv6 address comes bracketed, so
    /// that joining the port keeps a valid address): send to `{host}:{the port the client sent to}`.
    BareHost(String),
}

/// The targets of one site, with the pin and the re-home pickers.
struct TargetSet {
    targets: Vec<TargetSpec>,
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
    fn new(cfg: &UdpConfig) -> Self {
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

    fn len(&self) -> usize {
        self.targets.len()
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Mark a target down for [`DOWN_FOR`]: new picks pass it over while another one is up.
    fn mark_down(&self, idx: usize) {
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
    fn pick(&self, client_port: Option<u16>) -> Option<(usize, String)> {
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
    fn pick_untried(&self, tried: &[bool], client_port: Option<u16>) -> Option<(usize, String)> {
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

// ── Counters ───────────────────────────────────────────────────────────────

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
/// limiter are site-wide, so a range of ports does not multiply them.
pub struct SiteShared {
    pub sessions: Arc<SessionTable>,
    pub rate_limit: Option<Arc<IpRateLimiter>>,
}

impl SiteShared {
    pub fn new(cfg: &UdpConfig) -> Self {
        let limits = Limits::new(cfg.max_connections, cfg.max_connections_per_ip);
        Self {
            sessions: SessionTable::new(limits),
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
    targets: TargetSet,
    /// The idle timeout, resolved (`None` = never retire a quiet session).
    idle: Option<Duration>,
    /// Upstream datagrams expected per client datagram; `0` = never end a session early.
    responses_per_packet: u32,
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

    /// Build a spec that shares the site's session table and rate limiter. A site that claims a range of
    /// ports must keep its `maxConnections`, `maxConnectionsPerIp` and `rateLimitPerIp` site-wide: building
    /// a fresh table and limiter per port would multiply every cap by the number of ports in the range.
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
            targets: TargetSet::new(cfg),
            idle: cfg.idle_timeout(),
            responses_per_packet: cfg.responses_per_packet.unwrap_or(0),
            rate_limit: shared.rate_limit.clone(),
            proxy_policy,
            crypto,
            sessions: Arc::clone(&shared.sessions),
            counters: Counters::default(),
        }
    }

    /// The client address and payload a received (and, on a DTLS port, already decrypted) datagram carries, or
    /// `None` when the PROXY protocol policy drops it: a datagram from an address that is not a trusted source,
    /// or one that carries no valid header (the header is required on every datagram). A `LOCAL` header is a
    /// health check of the load balancer itself and keeps the address of the socket; a `PROXY` one replaces the
    /// address of the socket with the client it names — for the session, the caps and the rate limit alike. On a
    /// DTLS port the peer is the client itself, so a header inside the decrypted payload trusts the DTLS peer.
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
                    // A dead peer's DTLS engine must not live forever: the site's idle timeout, or the
                    // crypto default when the site never retires a quiet session.
                    crypto.sweep(idle.unwrap_or(crate::crypto::DEFAULT_IDLE));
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
                    // datagrams go straight back to the peer.
                    let (datagram, downlink) = match &spec.crypto {
                        Some(crypto) => {
                            let feed = crypto.decrypt(peer, &buf[..n]);
                            for out in &feed.to_peer {
                                let _ = listen.send_to(out, peer).await;
                            }
                            match feed.payload {
                                Some(payload) => (
                                    payload,
                                    Downlink::Crypto {
                                        wire: peer,
                                        crypto: Arc::clone(crypto),
                                    },
                                ),
                                None => continue,
                            }
                        }
                        None => (buf[..n].to_vec(), Downlink::Plain),
                    };
                    if let Some((client, payload)) = spec.ingress(&datagram, peer) {
                        deliver(&listen, &spec, client, payload, &downlink, &shutdown).await;
                    }
                }
                Err(e) => {
                    tracing::warn!(port = spec.port, error = %e, "UDP proxy: receive failed");
                }
            },
        }
    }
}

/// How a session's relay task reaches its client: straight back over the listening socket, or sealed
/// by the port's DTLS engine first. Pinned when the session's first datagram is delivered — a DTLS
/// client keeps its wire address (its 5-tuple is its DTLS session), so the pin holds for the session.
#[derive(Clone)]
enum Downlink {
    Plain,
    Crypto {
        wire: SocketAddr,
        crypto: Arc<dyn crate::crypto::PortCrypto>,
    },
}

/// Send one upstream datagram to `client`: plain, or sealed by the port's DTLS engine (one record per
/// datagram) to the DTLS session's wire address. Nothing goes out for a peer whose engine is gone (it
/// was swept or never finished its handshake) — the datagram is dropped, at-most-once, and the peer
/// renegotiates on its next one.
async fn send_downlink(
    listen: &UdpSocket,
    downlink: &Downlink,
    client: SocketAddr,
    payload: &[u8],
) {
    match downlink {
        Downlink::Plain => {
            let _ = listen.send_to(payload, client).await;
        }
        Downlink::Crypto { wire, crypto } => {
            for datagram in crypto.encrypt(*wire, payload) {
                let _ = listen.send_to(&datagram, *wire).await;
            }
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

// ── The relay task (one per session) ───────────────────────────────────────

/// An ephemeral local socket connected to `addr` (resolved first, so the local bind matches the target's
/// family): the source port the upstream sees, and the filter that makes only this target's datagrams
/// readable — and surfaces its ICMP as an error, which is what drives the re-home.
async fn connect_upstream(addr: &str) -> std::io::Result<UdpSocket> {
    let target = tokio::net::lookup_host(addr).await?.next().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("the target \"{addr}\" resolves to no address"),
        )
    })?;
    let bind = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind).await?;
    socket.connect(target).await?;
    Ok(socket)
}

/// The session's own task: owns the connected upstream socket, sends the queued client datagrams to it and
/// relays every upstream datagram back to the client from the listening socket. Ends — and frees its slot —
/// when the session goes quiet past `idleTimeoutSecs`, its `responsesPerPacket` account settles, or the site
/// shuts down.
#[allow(clippy::too_many_arguments)]
async fn relay(
    listen: Arc<UdpSocket>,
    spec: Arc<PortSpec>,
    client: SocketAddr,
    downlink: Downlink,
    mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    _permit: crate::session::Permit,
    state: Arc<crate::session::SessionState>,
    mut target_idx: usize,
    target_addr: String,
    mut shutdown: ShutdownWatch,
) {
    let mut upstream = match connect_upstream(&target_addr).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(
                port = spec.port,
                client = %client,
                target = %target_addr,
                error = %e,
                "UDP proxy: the pinned target does not resolve or connect — the session is dropped"
            );
            spec.targets.mark_down(target_idx);
            spec.sessions.remove(client);
            return;
        }
    };
    let mut outstanding: u64 = 0;
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let epoch = spec.sessions.epoch();
    loop {
        // The quiet deadline: how long this session may still sit still before it is retired. Recomputed on
        // every loop turn, so any datagram in either direction resets it.
        let quiet = match spec.idle {
            Some(idle) => {
                let quiet_ms = state.quiet_ms(epoch);
                let idle_ms = idle.as_millis() as u64;
                if quiet_ms >= idle_ms {
                    spec.sessions.remove(client);
                    return;
                }
                Some(idle_ms - quiet_ms)
            }
            None => None,
        };
        tokio::select! {
            _ = shutdown.changed() => {
                spec.sessions.remove(client);
                return;
            }
            _ = sleep_quiet(quiet) => continue, // recompute: a datagram may have landed in between
            item = rx.recv() => match item {
                Some(datagram) => {
                    state.touch(epoch);
                    forward(&spec, &mut upstream, &state, client, &datagram, &mut outstanding, &mut target_idx).await;
                }
                None => {
                    // The queue is gone (the table entry was removed): nothing left to relay.
                    spec.sessions.remove(client);
                    return;
                }
            },
            r = upstream.readable() => match r {
                Ok(()) => {
                    let mut drained = 0;
                    loop {
                        match upstream.try_recv(&mut buf) {
                            Ok(n) => {
                                state.touch(epoch);
                                if spec.responses_per_packet > 0 {
                                    if outstanding > 0 {
                                        outstanding -= 1;
                                        send_downlink(&listen, &downlink, client, &buf[..n]).await;
                                        spec.counters.relayed_to_client.fetch_add(1, Ordering::Relaxed);
                                        if outstanding == 0 {
                                            // The expected answers are in: end the session early (nginx
                                            // `proxy_responses`), so the upstream socket is not held for
                                            // the idle timeout after a finished exchange.
                                            spec.sessions.remove(client);
                                            return;
                                        }
                                    }
                                    // An upstream datagram nobody asked for is dropped: with
                                    // `responsesPerPacket` the operator vouched for one answer per packet.
                                } else {
                                    send_downlink(&listen, &downlink, client, &buf[..n]).await;
                                    spec.counters.relayed_to_client.fetch_add(1, Ordering::Relaxed);
                                }
                                drained += 1;
                                if drained >= DRAIN_PER_WAKE {
                                    break;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) if is_unreachable(&e) => {
                                spec.counters.upstream_errors.fetch_add(1, Ordering::Relaxed);
                                rehome(&spec, &mut upstream, client, &mut target_idx).await;
                                break;
                            }
                            Err(e) => {
                                spec.counters.upstream_errors.fetch_add(1, Ordering::Relaxed);
                                tracing::warn!(port = spec.port, client = %client, error = %e, "UDP proxy: upstream receive failed");
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    spec.counters.upstream_errors.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(port = spec.port, client = %client, error = %e, "UDP proxy: upstream readiness failed");
                }
            },
        }
    }
}

/// The never-ending quiet branch, for a site without an idle timeout.
async fn sleep_quiet(quiet_ms: Option<u64>) {
    match quiet_ms {
        Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        None => std::future::pending::<()>().await,
    }
}

/// Send one client datagram to the pinned target; on a failed send, re-home and retry the datagram on the
/// remaining targets, each once. When every target fails, the datagram is dropped (at-most-once) and the
/// session keeps its last socket: the next datagram pins nothing new — the pin outlives an outage, and a
/// later transport error re-homes it.
async fn forward(
    spec: &Arc<PortSpec>,
    upstream: &mut UdpSocket,
    _state: &crate::session::SessionState,
    client: SocketAddr,
    datagram: &[u8],
    outstanding: &mut u64,
    target_idx: &mut usize,
) {
    let client_port = Some(spec.port);
    let mut tried = vec![false; spec.targets.len()];
    tried[*target_idx] = true;
    if upstream.send(datagram).await.is_ok() {
        count_forwarded(spec, outstanding);
        return;
    }
    spec.counters
        .upstream_errors
        .fetch_add(1, Ordering::Relaxed);
    spec.targets.mark_down(*target_idx);
    tracing::warn!(
        port = spec.port,
        client = %client,
        target = %spec.targets.targets[*target_idx].raw,
        "UDP proxy: the pinned target refused the datagram — trying the remaining targets"
    );
    while let Some((next, addr)) = spec.targets.pick_untried(&tried, client_port) {
        tried[next] = true;
        let Ok(socket) = connect_upstream(&addr).await else {
            spec.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            spec.targets.mark_down(next);
            continue;
        };
        match socket.send(datagram).await {
            Ok(_) => {
                *upstream = socket;
                *target_idx = next;
                spec.counters.rehomes.fetch_add(1, Ordering::Relaxed);
                tracing::info!(
                    port = spec.port,
                    client = %client,
                    from = %spec.targets.targets[*target_idx].raw,
                    to = %spec.targets.targets[next].raw,
                    "UDP proxy: session re-homed"
                );
                count_forwarded(spec, outstanding);
                return;
            }
            Err(e) => {
                spec.counters
                    .upstream_errors
                    .fetch_add(1, Ordering::Relaxed);
                spec.targets.mark_down(next);
                tracing::warn!(port = spec.port, client = %client, target = %addr, error = %e, "UDP proxy: send to the next target failed");
            }
        }
    }
    tracing::warn!(
        port = spec.port,
        client = %client,
        "UDP proxy: every target refused the datagram — dropped (at-most-once)"
    );
}

/// Count a forwarded datagram and grow its `responsesPerPacket` account.
fn count_forwarded(spec: &Arc<PortSpec>, outstanding: &mut u64) {
    spec.counters
        .relayed_to_upstream
        .fetch_add(1, Ordering::Relaxed);
    if spec.responses_per_packet > 0 {
        *outstanding = outstanding.saturating_add(u64::from(spec.responses_per_packet));
    }
}

/// Re-home after an upstream transport error surfaced on receive (the ICMP of a datagram already sent, which
/// cannot be attributed and is not re-sent): try the other targets once each, and keep the old socket when
/// none takes over — the session stays, the next datagram goes to the old target, and a later error re-homes.
async fn rehome(
    spec: &Arc<PortSpec>,
    upstream: &mut UdpSocket,
    client: SocketAddr,
    target_idx: &mut usize,
) {
    let mut tried = vec![false; spec.targets.len()];
    tried[*target_idx] = true;
    let old = spec.targets.targets[*target_idx].raw.clone();
    while let Some((next, addr)) = spec.targets.pick_untried(&tried, Some(spec.port)) {
        tried[next] = true;
        if let Ok(socket) = connect_upstream(&addr).await {
            *upstream = socket;
            *target_idx = next;
            spec.counters.rehomes.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                port = spec.port,
                client = %client,
                from = %old,
                to = %addr,
                "UDP proxy: session re-homed after an upstream error"
            );
            return;
        }
        spec.counters
            .upstream_errors
            .fetch_add(1, Ordering::Relaxed);
        spec.targets.mark_down(next);
    }
    tracing::warn!(
        port = spec.port,
        client = %client,
        target = %old,
        "UDP proxy: no target took over after an upstream error — the session keeps its socket"
    );
}

/// `true` for the transport errors an upstream's ICMP produces: the target refused (port closed), reset the
/// path, or is not reachable at all. Any of them says the pinned target is bad, not that the site is.
fn is_unreachable(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::NetworkUnreachable
    )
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
        let policy = ProxyPolicy {
            trusted_sources: vec!["10.0.0.0/8".to_owned()],
            max_header_bytes: 4096,
        };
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
        let policy = ProxyPolicy {
            trusted_sources: vec!["10.0.0.0/8".to_owned()],
            max_header_bytes: 4096,
        };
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

    #[test]
    fn a_transport_refusal_is_recognized_as_unreachable() {
        assert!(is_unreachable(&std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused
        )));
        assert!(is_unreachable(&std::io::Error::from(
            std::io::ErrorKind::HostUnreachable
        )));
        assert!(!is_unreachable(&std::io::Error::from(
            std::io::ErrorKind::WouldBlock
        )));
        assert!(!is_unreachable(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
    }
}
