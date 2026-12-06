//! Integration tests for the UDP datagram proxy (`sites[].udp`, `--features udp`).
//!
//! Like `tests/tcp_proxy.rs` for the raw TCP mode: every test starts a real
//! conduit process with a `udp` site and pushes datagrams through it, so the
//! whole wiring (the bound port, the session table, the pinned upstream, the
//! relay task) is exercised end-to-end against a mock upstream on loopback.
//! The DTLS test additionally drives a real OpenSSL DTLS client against the
//! terminated port; it runs only with `--features udp-dtls`, like the feature
//! it exercises.

mod common;

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

/// A UDP echo upstream: every datagram it receives is counted and echoed, unchanged, to the address
/// it came from (the proxy's pinned ephemeral port). The peer addresses are recorded in order, so a
/// test can tell which pinned session (which ephemeral upstream port) handled which datagram.
struct EchoUpstream {
    addr: SocketAddr,
    received: Arc<AtomicUsize>,
    peers: Arc<Mutex<Vec<SocketAddr>>>,
    /// Tells the echo thread to stop when the test drops its handle.
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for EchoUpstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn spawn_echo_upstream() -> EchoUpstream {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind echo upstream");
    let addr = socket.local_addr().expect("local_addr");
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("read timeout");
    let received = Arc::new(AtomicUsize::new(0));
    let peers = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_socket = socket.try_clone().expect("clone echo upstream socket");
    let thread_received = Arc::clone(&received);
    let thread_peers = Arc::clone(&peers);
    let thread_stop = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut buf = [0u8; 65535];
        while !thread_stop.load(Ordering::SeqCst) {
            match thread_socket.recv_from(&mut buf) {
                Ok((n, peer)) => {
                    thread_received.fetch_add(1, Ordering::SeqCst);
                    thread_peers.lock().unwrap().push(peer);
                    let _ = thread_socket.send_to(&buf[..n], peer);
                }
                // The 200ms read timeout is the stop flag's tick; anything else ends the thread.
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => break,
            }
        }
    });
    EchoUpstream {
        addr,
        received,
        peers,
        stop,
    }
}

/// A client socket with a receive timeout, for tests that send a datagram and wait for one reply.
fn client_socket() -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind client");
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    socket
}

/// Round-trip one datagram through the proxy; `None` when nothing came back within the timeout.
fn roundtrip(socket: &UdpSocket, port: u16, payload: &[u8]) -> Option<Vec<u8>> {
    socket
        .send_to(payload, (std::net::IpAddr::from([127, 0, 0, 1]), port))
        .ok()?;
    let mut buf = [0u8; 65535];
    socket
        .recv_from(&mut buf)
        .ok()
        .map(|(n, _)| buf[..n].to_vec())
}

/// Serializes "pick ports, then start a server" across the test binary's parallel tests: the port
/// probes are dropped before the server binds them, so two tests probing at once could both claim
/// the same ports and the slower server would die with "address already in use". Under the lock the
/// ports are held by a bound server before the next test looks, and free_port's counter hands out a
/// fresh number to every caller, so the later test probes past the taken ports.
static START_SERVER: Mutex<()> = Mutex::new(());

/// A config with one `udp` site on `udp_port`, relaying to `upstream`, with `extra` merged into the
/// site's `udp` block.
fn start_udp_site(upstream: &SocketAddr, extra: serde_json::Value) -> (common::TestServer, u16) {
    let _serial = START_SERVER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let udp_port = common::free_port();
    let admin_port = common::free_port();
    let mut udp = json!({
        "targets": [format!("127.0.0.1:{}", upstream.port())],
    });
    if let Some(fields) = extra.as_object() {
        for (key, value) in fields {
            udp[key.as_str()] = value.clone();
        }
    }
    let config = json!({
        "global": { "admin": { "bind": format!("127.0.0.1:{admin_port}") } },
        "sites": [{ "port": udp_port, "udp": udp }],
    });
    let server = common::TestServer::start_with_config(udp_port, admin_port, config);
    (server, udp_port)
}

/// A config with one `udp` site on a two-port range, both free in the test process, with `extra`
/// merged into the site's `udp` block.
fn start_udp_range(
    upstream: &SocketAddr,
    extra: serde_json::Value,
) -> (common::TestServer, [u16; 2]) {
    let _serial = START_SERVER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Find two adjacent free ports (a free TCP port is almost always a free UDP port too; verify
    // both with a bind so the test never depends on "almost").
    let first = (0..50)
        .map(|_| common::free_port())
        .find(|p| {
            UdpSocket::bind(("127.0.0.1", *p)).is_ok()
                && UdpSocket::bind(("127.0.0.1", p + 1)).is_ok()
        })
        .expect("two adjacent free UDP ports");
    let admin_port = common::free_port();
    let mut udp = json!({
        "targets": [format!("127.0.0.1:{}", upstream.port())],
    });
    if let Some(fields) = extra.as_object() {
        for (key, value) in fields {
            udp[key.as_str()] = value.clone();
        }
    }
    let config = json!({
        "global": { "admin": { "bind": format!("127.0.0.1:{admin_port}") } },
        "sites": [{
            "port": format!("{}-{}", first, first + 1),
            "udp": udp,
        }],
    });
    let server = common::TestServer::start_with_config(first, admin_port, config);
    (server, [first, first + 1])
}

#[test]
fn a_datagram_is_relayed_to_the_target_and_the_answer_back() {
    let upstream = spawn_echo_upstream();
    let (_server, udp_port) = start_udp_site(&upstream.addr, json!({}));

    let socket = client_socket();
    let reply =
        roundtrip(&socket, udp_port, b"ping").expect("the datagram is relayed and answered");
    assert_eq!(reply, b"ping");
    assert_eq!(upstream.received.load(Ordering::SeqCst), 1);
}

#[test]
fn a_session_keeps_one_upstream_port_until_it_goes_idle() {
    let upstream = spawn_echo_upstream();
    let (_server, udp_port) = start_udp_site(&upstream.addr, json!({}));

    let socket = client_socket();
    assert_eq!(
        roundtrip(&socket, udp_port, b"one").as_deref(),
        Some(b"one".as_slice())
    );
    assert_eq!(
        roundtrip(&socket, udp_port, b"two").as_deref(),
        Some(b"two".as_slice())
    );
    // Both datagrams went through the same pinned session: one ephemeral upstream port.
    let peers = upstream.peers.lock().unwrap();
    assert_eq!(peers.len(), 2);
    assert_eq!(
        peers[0], peers[1],
        "the session is pinned to one upstream port"
    );
}

#[test]
fn the_idle_timeout_retires_the_session_and_the_next_datagram_repins() {
    let upstream = spawn_echo_upstream();
    let (_server, udp_port) = start_udp_site(&upstream.addr, json!({ "idleTimeoutSecs": 1 }));

    let socket = client_socket();
    assert_eq!(
        roundtrip(&socket, udp_port, b"one").as_deref(),
        Some(b"one".as_slice())
    );
    let first = upstream.peers.lock().unwrap()[0];

    // Past the idle timeout the relay task is gone; the next datagram is a new session on a new
    // ephemeral upstream port. The same client socket is reused, so a new upstream port is proof
    // of the retirement: a session that survived would keep answering from the first one. One
    // retry loop: the timeout is second-granular.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < deadline,
            "the session did not retire after the idle timeout"
        );
        std::thread::sleep(Duration::from_millis(1200));
        if roundtrip(&socket, udp_port, b"two").is_some() {
            break;
        }
    }
    let peers = upstream.peers.lock().unwrap();
    assert_eq!(
        peers.len(),
        2,
        "the second datagram went through a new session"
    );
    assert_ne!(
        first, peers[1],
        "the retired session's upstream port is not reused"
    );
}

#[test]
fn responses_per_packet_ends_the_session_after_the_answers_are_in() {
    let upstream = spawn_echo_upstream();
    // `idleTimeoutSecs: 0` never retires a session — so only `responsesPerPacket` can end this one.
    let (_server, udp_port) = start_udp_site(
        &upstream.addr,
        json!({ "responsesPerPacket": 1, "idleTimeoutSecs": 0 }),
    );

    let socket = client_socket();
    assert_eq!(
        roundtrip(&socket, udp_port, b"one").as_deref(),
        Some(b"one".as_slice())
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        roundtrip(&socket, udp_port, b"two").as_deref(),
        Some(b"two".as_slice())
    );
    let peers = upstream.peers.lock().unwrap();
    assert_eq!(peers.len(), 2);
    assert_ne!(
        peers[0], peers[1],
        "the settled session is gone; the second exchange re-pinned"
    );
}

#[test]
fn max_connections_refuses_a_second_client_but_keeps_the_first() {
    let upstream = spawn_echo_upstream();
    let (_server, udp_port) = start_udp_site(&upstream.addr, json!({ "maxConnections": 1 }));

    let first = client_socket();
    assert_eq!(
        roundtrip(&first, udp_port, b"first").as_deref(),
        Some(b"first".as_slice())
    );

    // A second client: the one session the cap allows is taken, so its datagrams are dropped.
    let second = client_socket();
    second
        .send_to(
            b"second",
            (std::net::IpAddr::from([127, 0, 0, 1]), udp_port),
        )
        .expect("the send itself always succeeds (UDP)");
    let mut buf = [0u8; 1024];
    assert!(
        second.recv_from(&mut buf).is_err(),
        "the second client's datagram is dropped by the cap"
    );

    // The first client's session is untouched.
    assert_eq!(
        roundtrip(&first, udp_port, b"again").as_deref(),
        Some(b"again".as_slice())
    );
}

#[test]
fn rate_limit_per_ip_drops_the_burst_over_the_rate() {
    let upstream = spawn_echo_upstream();
    let (_server, udp_port) = start_udp_site(
        &upstream.addr,
        json!({ "rateLimitPerIp": { "limit": 5, "windowSecs": 1 } }),
    );

    // A burst of 20 from one client: the bucket starts with `limit` tokens and refills slowly, so
    // most of the burst is dropped, and only a few datagrams are relayed.
    let socket = client_socket();
    let mut answered = 0;
    for i in 0..20u32 {
        if roundtrip(&socket, udp_port, format!("burst{i}").as_bytes()).is_some() {
            answered += 1;
        }
    }
    assert!(
        answered < 20,
        "a burst over the rate is dropped (answered {answered} of 20)"
    );
    assert!(
        answered >= 1,
        "the first datagrams inside the rate are relayed (answered {answered})"
    );
    assert_eq!(
        upstream.received.load(Ordering::SeqCst),
        answered,
        "exactly the relayed datagrams reached the upstream"
    );
}

#[test]
fn a_proxy_protocol_header_from_a_trusted_source_is_believed_and_others_are_dropped() {
    let upstream = spawn_echo_upstream();
    let _serial = START_SERVER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin_port = common::free_port();
    let udp_port = common::free_port();
    let config = json!({
        "global": { "admin": { "bind": format!("127.0.0.1:{admin_port}") } },
        "sites": [{
            "port": udp_port,
            "proxyProtocol": { "trustedSources": ["127.0.0.1/32"] },
            "udp": {
                "targets": [format!("127.0.0.1:{}", upstream.addr.port())],
            },
        }],
    });
    let _server = common::TestServer::start_with_config(udp_port, admin_port, config);

    // The trusted load balancer: a v2 datagram header naming itself as the client (a health check
    // would send LOCAL; here the header names the sender, so the echo comes back to it).
    let lb = UdpSocket::bind("127.0.0.1:0").expect("bind trusted lb");
    lb.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let lb_port = lb.local_addr().unwrap().port();
    let mut datagram = vec![
        0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
    ];
    datagram.extend_from_slice(&[0x21, 0x12]); // PROXY, INET + DGRAM
    datagram.extend_from_slice(&12u16.to_be_bytes());
    datagram.extend_from_slice(&[127, 0, 0, 1]); // source
    datagram.extend_from_slice(&[10, 0, 0, 5]); // destination
    datagram.extend_from_slice(&lb_port.to_be_bytes()); // source port
    datagram.extend_from_slice(&53u16.to_be_bytes()); // destination port
    datagram.extend_from_slice(b"via lb");
    lb.send_to(
        &datagram,
        (std::net::IpAddr::from([127, 0, 0, 1]), udp_port),
    )
    .expect("send to the proxy");
    let mut buf = [0u8; 1024];
    let (n, _) = lb
        .recv_from(&mut buf)
        .expect("the trusted header is believed");
    assert_eq!(&buf[..n], b"via lb");

    // An untrusted source (another address of the loopback net): dropped, whatever it carries.
    let stranger = UdpSocket::bind("127.0.0.2:0").expect("bind 127.0.0.2");
    stranger.set_read_timeout(Some(Duration::from_secs(2))).ok();
    stranger
        .send_to(
            &datagram,
            (std::net::IpAddr::from([127, 0, 0, 1]), udp_port),
        )
        .expect("send to the proxy");
    let mut buf = [0u8; 1024];
    assert!(
        stranger.recv_from(&mut buf).is_err(),
        "an untrusted source is not believed"
    );

    // A trusted source without a header is dropped too: on a proxyProtocol port every datagram
    // must carry the header.
    lb.send_to(
        b"no header",
        (std::net::IpAddr::from([127, 0, 0, 1]), udp_port),
    )
    .expect("send to the proxy");
    assert!(
        lb.recv_from(&mut buf).is_err(),
        "a trusted source still has to carry the header"
    );
    assert_eq!(
        upstream.received.load(Ordering::SeqCst),
        1,
        "only the believed datagram reached the upstream"
    );
}

#[test]
fn a_port_range_relays_on_every_port() {
    let upstream = spawn_echo_upstream();
    let (_server, ports) = start_udp_range(&upstream.addr, json!({}));
    for port in ports {
        let socket = client_socket();
        let reply = roundtrip(&socket, port, b"range").expect("the range port is bound and relays");
        assert_eq!(reply, b"range");
    }
    assert_eq!(
        upstream.received.load(Ordering::SeqCst),
        2,
        "each port's session reached the upstream"
    );
}

#[test]
fn the_session_cap_is_site_wide_across_a_port_range() {
    // maxConnections is a cap of the site, not of each port: a session opened on the first port of
    // the range consumes the whole budget, so a second client on the other port is refused.
    let upstream = spawn_echo_upstream();
    let (_server, ports) = start_udp_range(&upstream.addr, json!({ "maxConnections": 1 }));

    let first = client_socket();
    assert_eq!(
        roundtrip(&first, ports[0], b"one").as_deref(),
        Some(b"one".as_slice()),
        "the site's first session is admitted"
    );
    let second = client_socket();
    assert_eq!(
        roundtrip(&second, ports[1], b"two"),
        None,
        "the second client is refused by the site-wide cap, on the other port"
    );
    assert_eq!(
        upstream.received.load(Ordering::SeqCst),
        1,
        "the refused client's datagram never reached the upstream"
    );
}

// ── DTLS end-to-end (`--features udp-dtls`) ─────────────────────────────────

#[cfg(feature = "udp-dtls")]
mod dtls_end_to_end {
    use super::*;

    use openssl::asn1::Asn1Time;
    use openssl::bn::{BigNum, MsbOption};
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::ssl::{ErrorCode, SslConnector, SslMethod, SslStream, SslVerifyMode};
    use openssl::x509::{X509NameBuilder, X509};

    /// The in-memory wire a client DTLS engine rides (as `dtls.rs`'s terminator does on the server
    /// side): datagrams from the wire in, records out as datagrams.
    #[derive(Default)]
    struct Channel {
        inbox: VecDeque<Vec<u8>>,
        outbox: VecDeque<Vec<u8>>,
    }

    use std::collections::VecDeque;
    use std::io::{Read, Write};

    impl Channel {
        fn push(&mut self, datagram: &[u8]) {
            self.inbox.push_back(datagram.to_vec());
        }

        fn take_outbox(&mut self) -> Vec<Vec<u8>> {
            self.outbox.drain(..).collect()
        }
    }

    impl Read for Channel {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(front) = self.inbox.front_mut() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "no datagram",
                ));
            };
            let n = front.len().min(buf.len());
            buf[..n].copy_from_slice(&front[..n]);
            front.drain(..n);
            if front.is_empty() {
                self.inbox.pop_front();
            }
            Ok(n)
        }
    }

    impl Write for Channel {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.outbox.push_back(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn self_signed_pem(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "conduit.test").unwrap();
        let name = name.build();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_subject_name(&name).unwrap();
        cert.set_issuer_name(&name).unwrap();
        cert.set_pubkey(&key).unwrap();
        let mut serial = BigNum::new().unwrap();
        serial.rand(64, MsbOption::MAYBE_ZERO, false).unwrap();
        cert.set_serial_number(&serial.to_asn1_integer().unwrap())
            .unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        cert.sign(&key, MessageDigest::sha256()).unwrap();
        let cert = cert.build();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        std::fs::write(&cert_path, cert.to_pem().unwrap()).unwrap();
        std::fs::write(&key_path, key.private_key_to_pem_pkcs8().unwrap()).unwrap();
        (cert_path, key_path)
    }

    fn client_connector() -> openssl::ssl::SslConnector {
        let mut builder = SslConnector::builder(SslMethod::dtls()).unwrap();
        builder.set_verify(SslVerifyMode::NONE); // the test certificate is self-signed
        builder.build()
    }

    /// A DTLS client over one real UDP socket, driven by the test: records out go to the server,
    /// datagrams in from the server go to the engine.
    struct Client {
        socket: UdpSocket,
        server: SocketAddr,
        stream: SslStream<Channel>,
        handshaken: bool,
    }

    impl Client {
        fn new(server: SocketAddr) -> Self {
            let socket = UdpSocket::bind("127.0.0.1:0").expect("bind dtls client");
            socket
                .set_read_timeout(Some(Duration::from_millis(200)))
                .ok();
            let mut ssl = client_connector()
                .configure()
                .unwrap()
                .into_ssl("conduit.test")
                .unwrap();
            ssl.set_connect_state();
            Self {
                socket,
                server,
                stream: SslStream::new(ssl, Channel::default()).unwrap(),
                handshaken: false,
            }
        }

        /// Send the engine's pending records and feed one datagram back into the engine, if any.
        fn pump(&mut self) -> bool {
            let mut progressed = false;
            for datagram in self.stream.get_mut().take_outbox() {
                progressed = true;
                self.socket
                    .send_to(&datagram, self.server)
                    .expect("send to the dtls server");
            }
            let mut buf = [0u8; 65535];
            if let Ok((n, _)) = self.socket.recv_from(&mut buf) {
                progressed = true;
                self.stream.get_mut().push(&buf[..n]);
            }
            progressed
        }

        fn handshake(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.handshaken {
                assert!(
                    Instant::now() < deadline,
                    "the DTLS handshake did not finish"
                );
                self.pump();
                match self.stream.do_handshake() {
                    Ok(()) => self.handshaken = true,
                    Err(e)
                        if e.code() == ErrorCode::WANT_READ
                            || e.code() == ErrorCode::WANT_WRITE => {}
                    Err(e) => panic!("the DTLS handshake failed: {e}"),
                }
            }
        }

        /// One application-datagram round trip through the proxy, sealed both ways.
        fn roundtrip(&mut self, payload: &[u8]) -> Vec<u8> {
            self.stream.ssl_write(payload).expect("ssl_write");
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(Instant::now() < deadline, "no sealed answer came back");
                self.pump();
                let mut buf = [0u8; 16384];
                match self.stream.ssl_read(&mut buf) {
                    Ok(n) if n > 0 => return buf[..n].to_vec(),
                    Ok(_) => {}
                    Err(e)
                        if e.code() == ErrorCode::WANT_READ
                            || e.code() == ErrorCode::WANT_WRITE => {}
                    Err(e) => panic!("the sealed answer did not read: {e}"),
                }
            }
        }
    }

    fn start_dtls_site(
        cert: &std::path::Path,
        key: &std::path::Path,
    ) -> (common::TestServer, u16, EchoUpstream) {
        let upstream = spawn_echo_upstream();
        let _serial = START_SERVER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let udp_port = common::free_port();
        let admin_port = common::free_port();
        let config = json!({
            "global": { "admin": { "bind": format!("127.0.0.1:{admin_port}") } },
            "sites": [{
                "port": udp_port,
                "udp": {
                    "targets": [format!("127.0.0.1:{}", upstream.addr.port())],
                    "dtls": {
                        "cert": cert.to_str().unwrap(),
                        "key": key.to_str().unwrap(),
                    },
                },
            }],
        });
        let server = common::TestServer::start_with_config(udp_port, admin_port, config);
        (server, udp_port, upstream)
    }

    #[test]
    fn a_dtls_client_handshakes_and_relays_sealed_datagrams() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = self_signed_pem(dir.path());
        let (_server, udp_port, upstream) = start_dtls_site(&cert, &key);

        let mut client = Client::new(SocketAddr::from(([127, 0, 0, 1], udp_port)));
        client.handshake();
        let answer = client.roundtrip(b"secret over dtls");
        assert_eq!(answer, b"secret over dtls");
        assert_eq!(
            upstream.received.load(Ordering::SeqCst),
            1,
            "the decrypted payload reached the upstream in the clear"
        );
    }
}
