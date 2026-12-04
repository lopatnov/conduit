//! DTLS termination for a `udp` site (the `dtls` feature, issue #757).
//!
//! rustls has no DTLS, so the engine is OpenSSL. A datagram proxy has no accept: the socket is shared
//! with every client, so the terminator keeps one engine per wire peer (`SocketAddr`), drives it
//! whole-datagram — every UDP datagram in, every DTLS record out as its own datagram, a record never
//! spanning two — and forgets a peer whose state is swept or whose handshake fails. A swept or
//! forgotten peer simply renegotiates on its next datagram.
//!
//! The engine sits on an in-memory wire ([`Channel`]): datagrams the peer sent are pushed into its
//! inbox, the records it produces are collected from its outbox. OpenSSL's DTLS retransmission timer
//! is not exposed by the `openssl` crate, so a lost server flight is replayed when the client
//! retransmits its own (every real DTLS stack does); a lost client flight is covered by the same
//! machinery from the other side.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use openssl::ex_data::Index;
use openssl::pkey::{PKey, Private};
use openssl::rand::rand_bytes;
use openssl::sign::Signer;
use openssl::ssl::{ErrorCode, Ssl, SslAcceptor, SslContext, SslMethod, SslOptions, SslStream};
use openssl::x509::X509;

use crate::crypto::{Decrypted, PortCrypto};
use crate::throttle::Throttle;

/// The longest decrypted payload one DTLS record can carry (2^14, the TLS plaintext maximum).
const MAX_RECORD: usize = 16384;

/// The most engines one port's terminator holds at once. Each is an OpenSSL SSL object plus its
/// channel (kilobytes, not bytes), and a ClientHello from a fresh source address is enough to
/// create one — so a flood of forged first flights from many addresses would otherwise grow this
/// table without bound until the idle sweep. A datagram from a peer over the cap is dropped: the
/// peer retransmits (every real DTLS stack does), and the sweep frees engines as peers go quiet.
pub const MAX_ENGINES: usize = 10_000;

/// The length of a HelloVerifyRequest cookie: half a SHA-256 HMAC, plenty against forgery.
const COOKIE_LEN: usize = 16;

/// The length of the per-process cookie secret (bytes).
const COOKIE_SECRET_LEN: usize = 32;

/// The DTLS termination of one port: an engine per wire peer.
pub struct DtlsTerminator {
    ctx: SslContext,
    sessions: DashMap<SocketAddr, PeerSession>,
    /// Decides which engine errors are worth a log line (a client can cause them at will).
    throttle: Throttle,
    /// Decides which "the engine table is full" drops are worth a log line.
    full_throttle: Throttle,
}

struct PeerSession {
    stream: SslStream<Channel>,
    handshaken: bool,
    last_seen: Instant,
}

impl DtlsTerminator {
    /// The terminator of a port whose certificate and key are the PEM files at `cert` and `key`.
    /// A bad pair fails the start-up (the builder refuses the port, as it refuses a busy one).
    pub fn new(cert: &str, key: &str) -> anyhow::Result<Arc<Self>> {
        let cert_pem = std::fs::read(cert)
            .map_err(|e| anyhow::anyhow!("dtls: cannot read the certificate {cert}: {e}"))?;
        let cert = X509::from_pem(&cert_pem)
            .map_err(|e| anyhow::anyhow!("{cert} is not a readable PEM certificate: {e}"))?;
        let key_pem = std::fs::read(key)
            .map_err(|e| anyhow::anyhow!("dtls: cannot read the private key {key}: {e}"))?;
        let key = PKey::private_key_from_pem(&key_pem)
            .map_err(|e| anyhow::anyhow!("{key} is not a readable PEM private key: {e}"))?;
        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::dtls())?;
        builder.set_certificate(&cert)?;
        builder.set_private_key(&key)?;
        builder.check_private_key()?;
        enable_stateless_cookies(&mut builder)?;
        Ok(Self::with_context(builder.build().into_context()))
    }

    /// A terminator around a ready server context (tests build their own).
    pub fn with_context(ctx: SslContext) -> Arc<Self> {
        Arc::new(Self {
            ctx,
            sessions: DashMap::new(),
            throttle: Throttle::default(),
            full_throttle: Throttle::default(),
        })
    }

    /// A fresh engine for a peer seen for the first time.
    fn new_session(&self, peer: SocketAddr) -> Option<PeerSession> {
        let mut ssl = Ssl::new(&self.ctx).ok()?;
        // `Ssl::new` sets no side: without this, the handshake is refused ("connection type not set").
        ssl.set_accept_state();
        // The cookie callbacks read the wire peer from here; it must be set before the handshake runs.
        ssl.set_ex_data(peer_index(), peer);
        let stream = SslStream::new(ssl, Channel::default()).ok()?;
        Some(PeerSession {
            stream,
            handshaken: false,
            last_seen: Instant::now(),
        })
    }
}

impl PortCrypto for DtlsTerminator {
    fn decrypt(&self, peer: SocketAddr, datagram: &[u8]) -> Decrypted {
        // The engine cap is checked before the entry lock below: `entry` holds the peer's shard
        // write lock across `new_session`, and `len` re-locks every shard — checking inside would
        // deadlock on the very first datagram. A peer that already has an engine is never refused
        // for the cap; concurrent admissions can overshoot it by a few, which the sweep recovers.
        if !self.sessions.contains_key(&peer) && self.sessions.len() >= MAX_ENGINES {
            if let Some(n) = self.full_throttle.note() {
                tracing::warn!(
                    engines = MAX_ENGINES,
                    dropped = n,
                    "DTLS: the engine table is full — new peers are refused until the idle sweep frees one"
                );
            }
            return Decrypted::empty();
        }
        let mut session = match self.sessions.entry(peer) {
            Entry::Occupied(e) => e.into_ref(),
            Entry::Vacant(e) => match self.new_session(peer) {
                Some(s) => e.insert(s),
                None => return Decrypted::empty(),
            },
        };
        session.last_seen = Instant::now();
        session.stream.get_mut().push(datagram);

        // The handshake: driven as far as the datagrams in the inbox allow; a step that wants more
        // input ends it (the peer's next datagram continues it).
        while !session.handshaken {
            match session.stream.do_handshake() {
                Ok(()) => session.handshaken = true,
                Err(e) if e.code() == ErrorCode::WANT_READ || e.code() == ErrorCode::WANT_WRITE => {
                    return Decrypted {
                        payload: None,
                        to_peer: session.stream.get_mut().take_outbox(),
                    };
                }
                Err(e) => {
                    // A bad handshake or a broken record: the engine has queued its alert for the
                    // peer and is of no more use — the peer is forgotten and starts over.
                    if let Some(n) = self.throttle.note() {
                        tracing::warn!(errors = n, error = %e, "DTLS: dropped a peer's engine");
                    }
                    let to_peer = session.stream.get_mut().take_outbox();
                    drop(session);
                    self.sessions.remove(&peer);
                    return Decrypted {
                        payload: None,
                        to_peer,
                    };
                }
            }
        }
        // The application records the datagram(s) carried, until the inbox is empty or the peer closed.
        let mut payload: Vec<u8> = Vec::new();
        let mut buffer = [0u8; MAX_RECORD];
        loop {
            match session.stream.ssl_read(&mut buffer) {
                Ok(0) => {
                    // close_notify: the peer is done; our own close_notify is in the outbox.
                    let to_peer = session.stream.get_mut().take_outbox();
                    drop(session);
                    self.sessions.remove(&peer);
                    return Decrypted {
                        payload: payload.into_option(),
                        to_peer,
                    };
                }
                Ok(n) => payload.extend_from_slice(&buffer[..n]),
                Err(e) if e.code() == ErrorCode::WANT_READ || e.code() == ErrorCode::WANT_WRITE => {
                    break;
                }
                Err(e) => {
                    if let Some(n) = self.throttle.note() {
                        tracing::warn!(errors = n, error = %e, "DTLS: dropped a peer's engine");
                    }
                    let to_peer = session.stream.get_mut().take_outbox();
                    drop(session);
                    self.sessions.remove(&peer);
                    return Decrypted {
                        payload: payload.into_option(),
                        to_peer,
                    };
                }
            }
        }
        Decrypted {
            payload: payload.into_option(),
            to_peer: session.stream.get_mut().take_outbox(),
        }
    }

    fn encrypt(&self, peer: SocketAddr, payload: &[u8]) -> Vec<Vec<u8>> {
        let Some(mut session) = self.sessions.get_mut(&peer) else {
            return Vec::new();
        };
        if !session.handshaken {
            // A handshake still in flight carries no application data; the peer's own datagrams
            // drive it. Encrypting before it finishes would corrupt the record stream.
            return Vec::new();
        }
        session.last_seen = Instant::now();
        match session.stream.ssl_write(payload) {
            Ok(_) => session.stream.get_mut().take_outbox(),
            Err(_) => {
                // The engine is broken or the peer closed it: forget the peer, it starts over.
                drop(session);
                self.sessions.remove(&peer);
                Vec::new()
            }
        }
    }

    fn sweep(&self, idle: Duration) {
        if let Some(cutoff) = Instant::now().checked_sub(idle) {
            self.sessions.retain(|_, s| s.last_seen > cutoff);
        }
    }
}

/// Switch the context's handshakes to stateless DTLS cookies (RFC 6347 §4.2.1): the answer to a
/// ClientHello that carries no valid cookie is a bare HelloVerifyRequest, and the full flight
/// (the certificate) is only sent to a peer that has proved it can receive at its address.
///
/// Without this, a ClientHello with a **spoofed source address** makes the server send its
/// certificate flight to the victim: a few hundred request bytes buy a few kilobytes of answer —
/// an amplification vector no datagram service should ship. With it, a cookie only helps the
/// address it was issued for (it is an HMAC of the peer address under a per-process secret), so a
/// captured cookie is worthless from any other address and a spoofed ClientHello costs as much as
/// it sends. Real clients pay one extra round trip on the first handshake.
///
/// The callbacks never panic through the FFI boundary: an internal failure yields an empty cookie
/// (the handshake fails and the peer retries) or a failed verification, never an unwind.
fn enable_stateless_cookies(builder: &mut openssl::ssl::SslContextBuilder) -> anyhow::Result<()> {
    let mut secret = [0u8; COOKIE_SECRET_LEN];
    rand_bytes(&mut secret)?;
    let secret = Arc::new(secret);
    let peer_index = peer_index();
    // `SSL_OP_COOKIE_EXCHANGE` makes the handshake answer a cookieless ClientHello with a
    // HelloVerifyRequest and demand the cookie back — the callbacks here compute and check it.
    // These are the `SSL_CTX_set_cookie_*_cb` pair the handshake path uses; the "stateless" pair
    // only serves the separate `SSL_stateless()` API and is never called in a normal handshake.
    let secret_for_generate = Arc::clone(&secret);
    builder.set_cookie_generate_cb(move |ssl, buf| {
        let cookie = ssl
            .ex_data(peer_index)
            .map(|peer| cookie_of(&secret_for_generate, peer))
            .unwrap_or([0u8; COOKIE_LEN]);
        let n = cookie.len().min(buf.len());
        buf[..n].copy_from_slice(&cookie[..n]);
        Ok(n)
    });
    builder.set_cookie_verify_cb(move |ssl, cookie| {
        // The peer's address is on the Ssl the handshake runs on, where `new_session` put it.
        // OpenSSL has already checked the cookie's HMAC integrity; this binds it to the address.
        match ssl.ex_data(peer_index) {
            Some(peer) => {
                let expected = cookie_of(&secret, peer);
                cookie.len() == COOKIE_LEN && openssl::memcmp::eq(&expected, cookie)
            }
            None => false,
        }
    });
    builder.set_options(SslOptions::COOKIE_EXCHANGE);
    Ok(())
}

/// The Ssl ex-data slot an engine's wire peer is held under: one per process, read both by the
/// cookie callbacks and by [`DtlsTerminator::new_session`], so they always agree.
fn peer_index() -> Index<Ssl, SocketAddr> {
    static PEER_INDEX: std::sync::OnceLock<Index<Ssl, SocketAddr>> = std::sync::OnceLock::new();
    *PEER_INDEX.get_or_init(|| {
        Ssl::new_ex_index::<SocketAddr>()
            .expect("the process-global Ssl ex-data index for the wire peer is allocated once")
    })
}

/// The cookie for `peer`: HMAC-SHA256(secret, address)[:16]. An address-shaped MAC, so a cookie is
/// only valid for the wire address it was issued to. A mapped IPv6 address is hashed as the IPv4
/// address it carries: the same client must get the same cookie whatever form the listener saw.
fn cookie_of(secret: &[u8; COOKIE_SECRET_LEN], peer: &SocketAddr) -> [u8; COOKIE_LEN] {
    let mut message = Vec::with_capacity(18);
    match peer.ip() {
        std::net::IpAddr::V4(v4) => message.extend_from_slice(&v4.octets()),
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => message.extend_from_slice(&v4.octets()),
            None => message.extend_from_slice(&v6.octets()),
        },
    }
    message.extend_from_slice(&peer.port().to_be_bytes());
    let key = match PKey::<Private>::hmac(secret) {
        Ok(key) => key,
        Err(_) => return [0u8; COOKIE_LEN],
    };
    let mac = match Signer::new(openssl::hash::MessageDigest::sha256(), &key)
        .and_then(|mut signer| signer.update(&message).map(|_| signer))
        .and_then(|signer| signer.sign_to_vec())
    {
        Ok(mac) => mac,
        Err(_) => return [0u8; COOKIE_LEN],
    };
    let mut cookie = [0u8; COOKIE_LEN];
    cookie.copy_from_slice(&mac[..COOKIE_LEN]);
    cookie
}

/// The decrypted payload, if the datagram carried one (an empty read is not an app datagram).
trait IntoOption {
    fn into_option(self) -> Option<Vec<u8>>;
}

impl IntoOption for Vec<u8> {
    fn into_option(self) -> Option<Vec<u8>> {
        if self.is_empty() {
            None
        } else {
            Some(self)
        }
    }
}

/// The in-memory wire one engine rides: whole datagrams in, whole records out. A `read` hands over a
/// datagram's bytes and ends at its boundary (a DTLS record never spans two datagrams); a `write`
/// turns one call — OpenSSL emits one record per call — into one outgoing datagram.
#[derive(Default)]
struct Channel {
    inbox: VecDeque<Vec<u8>>,
    outbox: VecDeque<Vec<u8>>,
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::asn1::Asn1Time;
    use openssl::bn::{BigNum, MsbOption};
    use openssl::hash::MessageDigest;
    use openssl::pkey::Private;
    use openssl::rsa::Rsa;
    use openssl::ssl::{SslConnector, SslVerifyMode};
    use openssl::x509::X509NameBuilder;
    use std::net::Ipv4Addr;

    fn self_signed() -> (X509, PKey<Private>) {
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
        (cert.build(), key)
    }

    fn terminator() -> Arc<DtlsTerminator> {
        let (cert, key) = self_signed();
        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::dtls()).unwrap();
        builder.set_certificate(&cert).unwrap();
        builder.set_private_key(&key).unwrap();
        DtlsTerminator::with_context(builder.build().into_context())
    }

    /// A terminator whose context asks for stateless DTLS cookies — the shape `DtlsTerminator::new`
    /// builds for a real port.
    fn terminator_with_cookies() -> Arc<DtlsTerminator> {
        let (cert, key) = self_signed();
        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::dtls()).unwrap();
        builder.set_certificate(&cert).unwrap();
        builder.set_private_key(&key).unwrap();
        enable_stateless_cookies(&mut builder).unwrap();
        DtlsTerminator::with_context(builder.build().into_context())
    }

    /// The client half of an in-process handshake: its own engine on its own channel.
    struct Client {
        stream: SslStream<Channel>,
        handshaken: bool,
    }

    impl Client {
        fn new(connector: &SslConnector) -> Self {
            let mut ssl = connector
                .configure()
                .unwrap()
                .into_ssl("conduit.test")
                .unwrap();
            // `into_ssl` sets no side: without this, the handshake is refused.
            ssl.set_connect_state();
            Self {
                stream: SslStream::new(ssl, Channel::default()).unwrap(),
                handshaken: false,
            }
        }

        /// One step of the client engine; `false` when it wants nothing more right now.
        fn step(&mut self) -> bool {
            if !self.handshaken {
                match self.stream.do_handshake() {
                    Ok(()) => {
                        self.handshaken = true;
                        return true;
                    }
                    Err(e)
                        if e.code() == ErrorCode::WANT_READ
                            || e.code() == ErrorCode::WANT_WRITE =>
                    {
                        return true;
                    }
                    Err(e) => panic!("the client handshake failed: {e}"),
                }
            }
            false
        }
    }

    fn client_context() -> SslConnector {
        let mut builder = SslConnector::builder(SslMethod::dtls()).unwrap();
        builder.set_verify(SslVerifyMode::NONE); // the test certificate is self-signed
        builder.build()
    }

    /// Pump datagrams between the client and the terminator until both engines settle.
    fn pump(server: &DtlsTerminator, peer: SocketAddr, client: &mut Client) {
        for _ in 0..100 {
            let mut progressed = false;
            // The client's records go through the terminator...
            for datagram in client.stream.get_mut().take_outbox() {
                progressed = true;
                let Decrypted {
                    payload: _,
                    to_peer,
                } = server.decrypt(peer, &datagram);
                for back in to_peer {
                    client.stream.get_mut().push(&back);
                }
            }
            // ...and the client engine drives forward.
            progressed |= client.step();
            if !progressed {
                return;
            }
        }
        panic!("the handshake did not settle in 100 turns");
    }

    fn peer() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, 44444))
    }

    #[test]
    fn a_handshake_and_a_roundtrip_work() {
        let server = terminator();
        let peer = peer();
        let mut client = Client::new(&client_context());
        pump(&server, peer, &mut client);
        assert!(client.handshaken, "the handshake finished");

        // Server → client: the encrypted response reads back as its payload.
        let datagrams = server.encrypt(peer, b"upstream answer");
        assert!(!datagrams.is_empty());
        for datagram in &datagrams {
            client.stream.get_mut().push(datagram);
        }
        let mut buf = [0u8; MAX_RECORD];
        let n = client.stream.ssl_read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"upstream answer");

        // Client → server: the datagram decrypts to its payload.
        client.stream.ssl_write(b"client query").unwrap();
        let mut got = None;
        for datagram in client.stream.get_mut().take_outbox() {
            let Decrypted { payload, to_peer } = server.decrypt(peer, &datagram);
            assert!(to_peer.is_empty(), "an established session answers nothing");
            if let Some(p) = payload {
                got = Some(p);
            }
        }
        assert_eq!(got.as_deref(), Some(b"client query".as_slice()));
    }

    #[test]
    fn a_peer_without_an_engine_or_a_finished_handshake_gets_nothing_back() {
        let server = terminator();
        let peer = peer();
        assert!(server.encrypt(peer, b"nobody there").is_empty());

        // A handshake still in flight carries no application data: the client's first flight reaches
        // the terminator, whose reply is not pumped back, so the handshake never finishes.
        let mut client = Client::new(&client_context());
        for datagram in client.stream.get_mut().take_outbox() {
            server.decrypt(peer, &datagram);
        }
        assert!(server.encrypt(peer, b"too early").is_empty());
    }

    #[test]
    fn a_datagram_that_is_not_dtls_at_all_is_discarded_and_the_handshake_still_works() {
        let server = terminator();
        let peer = peer();
        // Bytes that do not even look like a DTLS record header are silently discarded (OpenSSL
        // dumps the record and waits): no payload, no answer, engine unharmed.
        let discarded = server.decrypt(peer, b"this is not dtls");
        assert!(discarded.payload.is_none());
        assert!(discarded.to_peer.is_empty());

        let mut client = Client::new(&client_context());
        pump(&server, peer, &mut client);
        assert!(client.handshaken);
    }

    #[test]
    fn a_record_that_looks_valid_but_is_broken_is_answered_with_an_alert_and_the_peer_starts_over()
    {
        let server = terminator();
        let peer = peer();
        // A well-formed DTLS 1.2 record header (handshake, epoch 0, seq 0) around a handshake
        // message with an unknown type: the engine answers with an alert and is dropped.
        let mut broken = vec![0x16, 0xFE, 0xFD, 0, 0];
        broken.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // sequence
        broken.extend_from_slice(&4u16.to_be_bytes()); // length
        broken.extend_from_slice(&[0xFF, 0, 0, 0]); // an unknown handshake message
        let answered = server.decrypt(peer, &broken);
        assert!(answered.payload.is_none());
        assert!(
            !answered.to_peer.is_empty(),
            "the engine answered with an alert"
        );

        // The broken engine is gone: a proper handshake still succeeds on the same address.
        let mut client = Client::new(&client_context());
        pump(&server, peer, &mut client);
        assert!(client.handshaken);
    }

    #[test]
    fn sweep_drops_quiet_peers_and_keeps_lively_ones() {
        let server = terminator();
        let peer = peer();
        let mut client = Client::new(&client_context());
        pump(&server, peer, &mut client);

        server.sweep(Duration::from_secs(3600));
        assert!(!server.encrypt(peer, b"still here").is_empty());

        std::thread::sleep(Duration::from_millis(15));
        server.sweep(Duration::from_millis(10));
        assert!(server.encrypt(peer, b"swept").is_empty());
    }

    #[test]
    fn a_handshake_with_cookies_still_works_and_ends_at_the_same_engine() {
        let server = terminator_with_cookies();
        let peer = peer();
        let mut client = Client::new(&client_context());
        pump(&server, peer, &mut client);
        assert!(
            client.handshaken,
            "the cookie round trip finished the handshake"
        );

        // The same engine answers application data after the cookie round trip.
        let datagrams = server.encrypt(peer, b"after cookies");
        assert!(!datagrams.is_empty());
        for datagram in &datagrams {
            client.stream.get_mut().push(datagram);
        }
        let mut buf = [0u8; MAX_RECORD];
        let n = client.stream.ssl_read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"after cookies");
    }

    #[test]
    fn a_cookie_is_bound_to_the_peer_it_was_issued_for() {
        // Two clients at two addresses: a cookie issued for one must not verify for the other.
        // Driving that through real engines would need a spoofed round trip, so this checks the
        // MAC the callbacks compute: the cookie of a peer differs from every other peer's.
        let secret = [7u8; COOKIE_SECRET_LEN];
        let a: SocketAddr = "192.0.2.1:44444".parse().unwrap();
        let b: SocketAddr = "192.0.2.1:44445".parse().unwrap();
        let c: SocketAddr = "192.0.2.2:44444".parse().unwrap();
        assert_ne!(cookie_of(&secret, &a), cookie_of(&secret, &b));
        assert_ne!(cookie_of(&secret, &a), cookie_of(&secret, &c));
        assert_eq!(
            cookie_of(&secret, &a),
            cookie_of(&secret, &a),
            "deterministic"
        );
        // The mapped form carries the IPv4 address, and so gets the IPv4 cookie.
        let mapped: SocketAddr = "[::ffff:192.0.2.1]:44444".parse().unwrap();
        assert_eq!(cookie_of(&secret, &a), cookie_of(&secret, &mapped));
    }

    #[test]
    fn a_peer_over_the_engine_cap_gets_no_engine() {
        let server = terminator();
        // Fill the table to the cap with engines that never finish their handshake (so the sweep
        // of real traffic would not have freed them).
        let (cert, key) = self_signed();
        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::dtls()).unwrap();
        builder.set_certificate(&cert).unwrap();
        builder.set_private_key(&key).unwrap();
        let ctx = builder.build().into_context();
        for i in 0..MAX_ENGINES {
            let peer: SocketAddr =
                SocketAddr::from(([10, 0, 0, (i % 250) as u8 + 1], 40000 + (i % 20000) as u16));
            // Two addresses can collide across i; a duplicate insert would replace, leaving the
            // table one short — redo the last one until the table is exactly full.
            if server.sessions.contains_key(&peer) {
                continue;
            }
            let mut ssl = Ssl::new(&ctx).unwrap();
            ssl.set_accept_state();
            server.sessions.insert(
                peer,
                PeerSession {
                    stream: SslStream::new(ssl, Channel::default()).unwrap(),
                    handshaken: false,
                    last_seen: Instant::now(),
                },
            );
            if server.sessions.len() >= MAX_ENGINES {
                break;
            }
        }
        assert_eq!(server.sessions.len(), MAX_ENGINES);

        // One more peer: refused, nothing created, nothing answered.
        let extra: SocketAddr = "10.1.1.1:44444".parse().unwrap();
        let out = server.decrypt(extra, b"any datagram");
        assert!(out.payload.is_none());
        assert!(out.to_peer.is_empty());
        assert!(
            !server.sessions.contains_key(&extra),
            "no engine over the cap"
        );
        assert_eq!(server.sessions.len(), MAX_ENGINES);

        // A peer already in the table is served as before (the cap is for new peers only): its
        // engine takes the datagram and stays — nonsense bytes are discarded, the handshake only
        // waits for a real ClientHello.
        let held = *server.sessions.iter().next().unwrap().key();
        let out = server.decrypt(held, b"garbage for the held engine");
        assert!(out.payload.is_none());
        assert!(out.to_peer.is_empty());
        assert!(
            server.sessions.contains_key(&held),
            "the held engine was served, not refused for the cap"
        );
        assert_eq!(server.sessions.len(), MAX_ENGINES);

        // With a slot freed, the refused peer is admitted.
        server.sessions.remove(&held);
        let out = server.decrypt(extra, b"the datagram again");
        assert!(
            out.to_peer.is_empty(),
            "a fresh engine answers only the handshake"
        );
        assert!(
            server.sessions.contains_key(&extra),
            "a freed slot admits the peer again"
        );
    }
}
