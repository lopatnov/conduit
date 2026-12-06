//! One session's relay task and its two directions: the client datagrams queued by the listen loop go to
//! the pinned upstream, every upstream datagram goes back to the client from the listening socket (the
//! client's NAT expects the site's port as the source). A transport error on the pinned target re-homes the
//! session onto the next target: the remaining ones are tried once each per datagram — a bounded retry, never
//! a retransmission storm. The datagram that is in hand when the send fails is retried on the next target; one
//! already lost upstream cannot be attributed to the error and is not re-sent.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use pingora_core::server::ShutdownWatch;
use tokio::net::UdpSocket;

use crate::proxy::{PortSpec, MAX_DATAGRAM};

/// Upstream datagrams a relay task drains per wake before it looks at the other directions again, so one
/// fast upstream cannot starve the rest of the site.
const DRAIN_PER_WAKE: usize = 16;

/// How a session's relay task reaches its client: straight back over the listening socket, or sealed
/// by the port's DTLS engine first. Pinned when the session's first datagram is delivered — a DTLS
/// client keeps its wire address (its 5-tuple is its DTLS session), so the pin holds for the session.
/// The address is the *wire peer*, not the client the PROXY header names: behind a load balancer the
/// header's source is the session key (caps, rate limit), but the reply must ride the wire 5-tuple the
/// client's NAT expects, or the balancer's stack drops it.
#[derive(Clone)]
pub(crate) enum Downlink {
    Plain {
        wire: SocketAddr,
    },
    Crypto {
        wire: SocketAddr,
        crypto: Arc<dyn crate::crypto::PortCrypto>,
    },
}

/// Send one upstream datagram back over the session's downlink: plain to the wire peer, or sealed by
/// the port's DTLS engine (one record per datagram). Returns whether anything went out: an engine that
/// was swept (or never finished its handshake) produces no datagrams, and a failed send produces none —
/// neither may be counted as a delivered reply.
pub(crate) async fn send_downlink(listen: &UdpSocket, downlink: &Downlink, payload: &[u8]) -> bool {
    match downlink {
        Downlink::Plain { wire } => listen.send_to(payload, *wire).await.is_ok(),
        Downlink::Crypto { wire, crypto } => {
            let mut sent = false;
            for datagram in crypto.encrypt(*wire, payload) {
                sent |= listen.send_to(&datagram, *wire).await.is_ok();
            }
            sent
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
pub(crate) async fn relay(
    listen: Arc<UdpSocket>,
    spec: Arc<PortSpec>,
    client: SocketAddr,
    downlink: Downlink,
    mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    _permit: crate::session::Permit,
    state: Arc<crate::session::SessionState>,
    mut target_idx: usize,
    mut target_addr: String,
    mut shutdown: ShutdownWatch,
) {
    // Connect to the pinned target; on a refusal, try the remaining targets once each — the rule the
    // forward path applies to a failed send — and pin the session to the first that takes over. Only
    // when every target fails is the queued datagram dropped and the session removed. The tried set
    // lives across the iterations: rebuilt per attempt it would forget the earlier failures and a
    // site whose every target is down would spin between them forever, holding its session slot.
    let mut tried = vec![false; spec.targets.len()];
    let mut upstream = loop {
        match connect_upstream(&target_addr).await {
            Ok(s) => break s,
            Err(e) => {
                tracing::warn!(
                    port = spec.port,
                    client = %client,
                    target = %target_addr,
                    error = %e,
                    "UDP proxy: the pinned target does not resolve or connect — trying the remaining targets"
                );
                spec.targets.mark_down(target_idx);
                tried[target_idx] = true;
                match spec.targets.pick_untried(&tried, Some(spec.port)) {
                    Some((next, addr)) => {
                        spec.counters.rehomes.fetch_add(1, Ordering::Relaxed);
                        target_idx = next;
                        target_addr = addr;
                    }
                    None => {
                        spec.sessions.remove(client);
                        return;
                    }
                }
            }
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
                    // Retire the session. A datagram ingress queued between the quiet sample and this
                    // removal is still in the queue: drain it before the socket closes, so the removal
                    // racing admission cannot silently drop a datagram that was already accepted.
                    spec.sessions.remove(client);
                    while let Ok(datagram) = rx.try_recv() {
                        forward(
                            &spec,
                            &mut upstream,
                            &state,
                            client,
                            &datagram,
                            &mut outstanding,
                            &mut target_idx,
                        )
                        .await;
                    }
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
                                        if send_downlink(&listen, &downlink, &buf[..n]).await {
                                            spec.counters.relayed_to_client.fetch_add(1, Ordering::Relaxed);
                                        }
                                        if outstanding == 0 {
                                            // The expected answers are in: end the session early (nginx
                                            // `proxy_responses`), so the upstream socket is not held for
                                            // the idle timeout after a finished exchange. A datagram may
                                            // still be queued behind the request this answer belongs to —
                                            // a client that pipelined A and B faster than A's answer
                                            // arrived — so admission is closed first (the table entry
                                            // removed, ingress can no longer queue here) and everything
                                            // already accepted is relayed; its answers retire the
                                            // session in turn.
                                            spec.sessions.remove(client);
                                            while let Ok(datagram) = rx.try_recv() {
                                                state.touch(epoch);
                                                forward(&spec, &mut upstream, &state, client, &datagram, &mut outstanding, &mut target_idx).await;
                                            }
                                            if outstanding == 0 {
                                                return;
                                            }
                                            // Answers of the datagrams just forwarded are still owed:
                                            // the readable branch relays them and retires the session
                                            // when the count settles again.
                                        }
                                    }
                                    // An upstream datagram nobody asked for is dropped: with
                                    // `responsesPerPacket` the operator vouched for one answer per packet.
                                } else {
                                    if send_downlink(&listen, &downlink, &buf[..n]).await {
                                        spec.counters.relayed_to_client.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                drained += 1;
                                if drained >= DRAIN_PER_WAKE {
                                    break;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) if is_unreachable(&e) => {
                                spec.counters.upstream_errors.fetch_add(1, Ordering::Relaxed);
                                // The same verdict the send-error path gives: this target is bad, so new
                                // sessions on the port must not pick it while another one is up.
                                spec.targets.mark_down(target_idx);
                                rehome(&spec, &mut upstream, client, &mut target_idx, &mut outstanding).await;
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
    if upstream.send(datagram).await.is_ok() {
        count_forwarded(spec, outstanding);
        return;
    }
    let mut tried = vec![false; spec.targets.len()];
    tried[*target_idx] = true;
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
                let from = spec.targets.targets[*target_idx].raw.clone();
                *upstream = socket;
                *target_idx = next;
                // The old socket is closed: the replies it still owed can no longer arrive, so the new
                // target's account starts empty instead of inheriting debt it can never pay.
                *outstanding = 0;
                spec.counters.rehomes.fetch_add(1, Ordering::Relaxed);
                tracing::info!(
                    port = spec.port,
                    client = %client,
                    from = %from,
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
/// A takeover resets the `responsesPerPacket` account: the old socket is closed, its replies can no longer
/// arrive, and debt it leaves on the counter would stall the session's early retirement.
async fn rehome(
    spec: &Arc<PortSpec>,
    upstream: &mut UdpSocket,
    client: SocketAddr,
    target_idx: &mut usize,
    outstanding: &mut u64,
) {
    let mut tried = vec![false; spec.targets.len()];
    tried[*target_idx] = true;
    let old = spec.targets.targets[*target_idx].raw.clone();
    while let Some((next, addr)) = spec.targets.pick_untried(&tried, Some(spec.port)) {
        tried[next] = true;
        if let Ok(socket) = connect_upstream(&addr).await {
            *upstream = socket;
            *target_idx = next;
            *outstanding = 0;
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
    use crate::config::UdpConfig;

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

    // ── The harness: a real listening socket, a client socket, and the test itself as the upstream ──

    struct Rig {
        spec: Arc<PortSpec>,
        listen: Arc<UdpSocket>,
        upstream: UdpSocket,
        client: (UdpSocket, SocketAddr),
        shutdown_tx: tokio::sync::watch::Sender<bool>,
    }

    impl Rig {
        /// A site with one target (the socket the test drives as the upstream), the given idle timeout and
        /// `responsesPerPacket`, and a listening socket to match. The client socket is bound but sends nothing
        /// by itself: the test feeds datagrams through the session queue like the listen loop would.
        async fn new(idle_timeout_secs: Option<u64>, responses_per_packet: Option<u32>) -> Self {
            let listen = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let client_addr = client_socket.local_addr().unwrap();
            let cfg = UdpConfig {
                targets: vec![upstream.local_addr().unwrap().to_string()],
                idle_timeout_secs,
                responses_per_packet,
                ..UdpConfig::default()
            };
            let spec = Arc::new(PortSpec::new(
                0,
                listen.local_addr().unwrap().port(),
                &cfg,
                None,
                None,
            ));
            let (shutdown_tx, _) = tokio::sync::watch::channel(false);
            Self {
                spec,
                listen,
                upstream,
                client: (client_socket, client_addr),
                shutdown_tx,
            }
        }

        /// Create the session (as the listen loop does on a first datagram) and spawn its relay task pinned
        /// to `target` (a raw target string of the config, indexed from 0).
        async fn spawn_relay(&self, target_idx: usize) -> tokio::sync::mpsc::Sender<Vec<u8>> {
            let target = self.spec.targets.targets[target_idx].raw.clone();
            let new = self
                .spec
                .sessions
                .get_or_create(self.client.1, target.clone())
                .expect("the first session is always admitted")
                .1
                .expect("get_or_create created one");
            let upstream_addr = target.clone();
            tokio::spawn(relay(
                Arc::clone(&self.listen),
                Arc::clone(&self.spec),
                self.client.1,
                Downlink::Plain {
                    wire: self.client.1,
                },
                new.rx,
                new.permit,
                new.state,
                target_idx,
                upstream_addr,
                self.shutdown_tx.subscribe(),
            ));
            new.tx
        }

        async fn upstream_recv(&self) -> (Vec<u8>, SocketAddr) {
            let mut buf = vec![0u8; MAX_DATAGRAM];
            let (n, peer) =
                tokio::time::timeout(Duration::from_secs(10), self.upstream.recv_from(&mut buf))
                    .await
                    .expect("the upstream got a datagram in time")
                    .expect("recv_from works");
            (buf[..n].to_vec(), peer)
        }

        /// The upstream's answer back over the wire to `peer` — the socket the request came from (the
        /// relay's ephemeral upstream socket; the relay forwards it to the client from the site's port).
        async fn upstream_reply(&self, peer: SocketAddr, payload: &[u8]) {
            self.upstream.send_to(payload, peer).await.unwrap();
        }

        async fn client_recv(&self) -> Vec<u8> {
            let mut buf = vec![0u8; MAX_DATAGRAM];
            let (n, _) =
                tokio::time::timeout(Duration::from_secs(5), self.client.0.recv_from(&mut buf))
                    .await
                    .expect("the client got an answer in time")
                    .expect("recv_from works");
            buf[..n].to_vec()
        }
    }

    /// A client datagram goes to the pinned upstream and the answer comes back from the listening socket.
    #[tokio::test]
    async fn a_client_datagram_is_relayed_and_the_answer_rides_the_listening_socket() {
        let rig = Rig::new(None, None).await;
        let tx = rig.spawn_relay(0).await;

        tx.send(b"ping".to_vec()).await.unwrap();
        let (payload, peer) = rig.upstream_recv().await;
        assert_eq!(payload, b"ping");
        rig.upstream_reply(peer, b"pong").await;
        assert_eq!(rig.client_recv().await, b"pong");

        assert_eq!(
            rig.spec
                .counters
                .relayed_to_upstream
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            rig.spec.counters.relayed_to_client.load(Ordering::Relaxed),
            1
        );
        assert!(
            rig.spec.sessions.get(rig.client.1).is_some(),
            "with no responsesPerPacket the session outlives the exchange"
        );
        rig.shutdown_tx.send(true).unwrap();
    }

    /// `responsesPerPacket` ends the session once the expected answers have settled.
    #[tokio::test]
    async fn responses_per_packet_retires_the_session_after_the_answers() {
        let rig = Rig::new(None, Some(1)).await;
        let tx = rig.spawn_relay(0).await;

        tx.send(b"one".to_vec()).await.unwrap();
        let (_, peer) = rig.upstream_recv().await;
        rig.upstream_reply(peer, b"1").await;
        assert_eq!(rig.client_recv().await, b"1");

        tokio::time::timeout(Duration::from_secs(5), async {
            while rig.spec.sessions.get(rig.client.1).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session retires once the reply count settles");
    }

    /// A datagram queued behind the request the last answer belongs to is relayed before the
    /// `responsesPerPacket` end: the client that pipelines A and B faster than A's answer arrives
    /// gets both upstream (and both answers), nothing accepted is dropped.
    #[tokio::test]
    async fn a_datagram_queued_behind_the_last_answer_is_still_relayed() {
        let rig = Rig::new(None, Some(1)).await;
        let tx = rig.spawn_relay(0).await;

        tx.send(b"A".to_vec()).await.unwrap();
        let (_, peer) = rig.upstream_recv().await;
        // B is queued before A is answered, so the early end always finds it: the relay sees the answer,
        // closes admission and drains — B must ride that drain to the upstream, and both answers must
        // reach the client, whichever select arm wins.
        tx.send(b"B".to_vec()).await.unwrap();
        rig.upstream_reply(peer, b"a").await;
        let (payload, peer) = rig.upstream_recv().await;
        assert_eq!(payload, b"B", "B is not dropped by the early end");
        rig.upstream_reply(peer, b"b").await;
        let answers = [rig.client_recv().await, rig.client_recv().await];
        assert!(
            answers.contains(&b"a".to_vec()) && answers.contains(&b"b".to_vec()),
            "{answers:?}"
        );

        assert_eq!(
            rig.spec
                .counters
                .relayed_to_upstream
                .load(Ordering::Relaxed),
            2
        );
        assert_eq!(
            rig.spec.counters.relayed_to_client.load(Ordering::Relaxed),
            2
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while rig.spec.sessions.get(rig.client.1).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session ends after B's answer settles");
    }

    /// A session quiet past the idle timeout is retired and its slot freed.
    #[tokio::test]
    async fn the_idle_timeout_retires_a_quiet_session() {
        let rig = Rig::new(Some(1), None).await; // the smallest timeout the config can say
        let tx = rig.spawn_relay(0).await;
        tx.send(b"only".to_vec()).await.unwrap();
        assert_eq!(rig.upstream_recv().await.0, b"only");

        tokio::time::timeout(Duration::from_secs(10), async {
            while rig.spec.sessions.get(rig.client.1).is_some() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("a session quiet past the idle timeout is retired");
        // The relay task itself has ended: its channel is closed, a next queue send fails.
        tokio::time::timeout(Duration::from_secs(5), tx.closed())
            .await
            .expect("the relay task dropped its receiver");
    }

    /// The pinned target that does not resolve costs one retry: the relay moves to the remaining target
    /// and the session works there.
    #[tokio::test]
    async fn a_first_pick_that_fails_to_resolve_tries_the_remaining_target() {
        let listen = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client.local_addr().unwrap();
        // `.invalid` is reserved and never resolves (RFC 6761), so the pinned first target fails the
        // lookup and the remaining one (the echo socket) must take over.
        let cfg = UdpConfig {
            targets: vec![
                "conduit-does-not-resolve.invalid:53".to_owned(),
                upstream.local_addr().unwrap().to_string(),
            ],
            ..UdpConfig::default()
        };
        let spec = Arc::new(PortSpec::new(
            0,
            listen.local_addr().unwrap().port(),
            &cfg,
            None,
            None,
        ));
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let new = spec
            .sessions
            .get_or_create(
                client_addr,
                "conduit-does-not-resolve.invalid:53".to_owned(),
            )
            .unwrap()
            .1
            .unwrap();
        tokio::spawn(relay(
            Arc::clone(&listen),
            Arc::clone(&spec),
            client_addr,
            Downlink::Plain { wire: client_addr },
            new.rx,
            new.permit,
            new.state,
            0,
            "conduit-does-not-resolve.invalid:53".to_owned(),
            shutdown_rx,
        ));

        new.tx
            .send(b"via the second target".to_vec())
            .await
            .unwrap();
        let mut buf = vec![0u8; MAX_DATAGRAM];
        // 15s, not 5: a slow resolver (a CI box waiting out its DNS timeouts on the reserved name)
        // delays only the first, failing lookup — the takeover and the datagram itself are instant.
        let n = tokio::time::timeout(Duration::from_secs(15), upstream.recv(&mut buf))
            .await
            .expect("the datagram reached the second target")
            .unwrap();
        assert_eq!(&buf[..n], b"via the second target");
        assert_eq!(
            spec.counters.rehomes.load(Ordering::Relaxed),
            1,
            "the takeover counted"
        );
        shutdown_tx.send(true).unwrap();
        let _ = client;
    }

    /// Every target failing at pin time ends the session — the remaining ones are tried once each and,
    /// when none takes over, the session is removed and the relay task exits. A `tried` set rebuilt per
    /// attempt would forget the earlier failures and spin between two dead targets forever, holding the
    /// session slot and the permit (the spin is why this test bounds the wait at all).
    #[tokio::test]
    async fn every_target_failing_at_pin_time_ends_the_session() {
        let listen = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client.local_addr().unwrap();
        // Both targets are reserved names that never resolve (RFC 6761).
        let cfg = UdpConfig {
            targets: vec![
                "conduit-does-not-resolve.invalid:53".to_owned(),
                "conduit-does-not-resolve-either.invalid:53".to_owned(),
            ],
            ..UdpConfig::default()
        };
        let spec = Arc::new(PortSpec::new(
            0,
            listen.local_addr().unwrap().port(),
            &cfg,
            None,
            None,
        ));
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let new = spec
            .sessions
            .get_or_create(
                client_addr,
                "conduit-does-not-resolve.invalid:53".to_owned(),
            )
            .unwrap()
            .1
            .unwrap();
        tokio::spawn(relay(
            Arc::clone(&listen),
            Arc::clone(&spec),
            client_addr,
            Downlink::Plain { wire: client_addr },
            new.rx,
            new.permit,
            new.state,
            0,
            "conduit-does-not-resolve.invalid:53".to_owned(),
            shutdown_rx,
        ));

        new.tx
            .send(b"nobody will take this".to_vec())
            .await
            .unwrap();
        // 20s, not less: a slow resolver (a CI box waiting out its DNS timeouts) delays each of the two
        // failing lookups; the loop itself ends on the second failure.
        tokio::time::timeout(Duration::from_secs(20), new.tx.closed())
            .await
            .expect("the session ends when every target fails at pin time");
        assert!(
            spec.sessions.get(client_addr).is_none(),
            "the ended session freed its slot"
        );
        assert_eq!(
            spec.counters.rehomes.load(Ordering::Relaxed),
            1,
            "the one move to the remaining target counted, and the loop stopped there"
        );
        // The relay has already returned and dropped its shutdown receiver, so the channel is closed:
        // the flag is best-effort here (its absence ends nothing that is still running).
        let _ = shutdown_tx.send(true);
        let _ = client;
    }

    /// An upstream refusal — the ICMP of a datagram already sent — marks the target down and re-homes the
    /// session onto the next one; the datagram that drew the refusal is retried there, so it still arrives.
    /// The kernel reports the pending ICMP on the socket's next syscall: on Linux tokio's `readable()` does
    /// not wake for a bare error, so the relay learns of the refusal on its next send (the `forward` path);
    /// the receive-side branch covers the platforms where readiness does surface it. The test keeps the
    /// datagrams coming until one of them draws the refusal, whatever moment the kernel picks.
    #[tokio::test]
    async fn an_upstream_refusal_rehomes_the_session_onto_the_next_target() {
        let listen = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client.local_addr().unwrap();
        // A UDP port nothing listens on: one is taken here and released, so the test does not depend
        // on a well-known port (something may listen on the discard port) and never on a busy one.
        let refused_addr = {
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            socket.local_addr().unwrap()
        };
        let refused_target = format!("127.0.0.1:{}", refused_addr.port());
        let cfg = UdpConfig {
            targets: vec![
                refused_target.clone(),
                upstream.local_addr().unwrap().to_string(),
            ],
            ..UdpConfig::default()
        };
        let spec = Arc::new(PortSpec::new(
            0,
            listen.local_addr().unwrap().port(),
            &cfg,
            None,
            None,
        ));
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let new = spec
            .sessions
            .get_or_create(client_addr, refused_target.clone())
            .unwrap()
            .1
            .unwrap();
        tokio::spawn(relay(
            Arc::clone(&listen),
            Arc::clone(&spec),
            client_addr,
            Downlink::Plain { wire: client_addr },
            new.rx,
            new.permit,
            new.state,
            0,
            refused_target,
            shutdown_rx,
        ));

        let mut buf = vec![0u8; MAX_DATAGRAM];
        let n = tokio::time::timeout(Duration::from_secs(20), async {
            for i in 0..40u32 {
                if new
                    .tx
                    .send(format!("datagram {i}").into_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            upstream.recv(&mut buf).await
        })
        .await
        .expect("a datagram reached the live target after the refusal")
        .unwrap();
        assert!(
            buf[..n].starts_with(b"datagram "),
            "the delivered datagram is the one the refusal was drawn with: {}",
            String::from_utf8_lossy(&buf[..n])
        );
        assert_eq!(
            spec.counters.rehomes.load(Ordering::Relaxed),
            1,
            "the takeover counted"
        );
        assert_eq!(
            spec.counters.upstream_errors.load(Ordering::Relaxed),
            1,
            "exactly one send drew the refusal"
        );
        shutdown_tx.send(true).unwrap();
    }
}
