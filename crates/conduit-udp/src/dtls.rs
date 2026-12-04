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
use openssl::pkey::PKey;
use openssl::ssl::{ErrorCode, Ssl, SslAcceptor, SslContext, SslMethod, SslStream};
use openssl::x509::X509;

use crate::crypto::{Decrypted, PortCrypto};
use crate::throttle::Throttle;

/// The longest decrypted payload one DTLS record can carry (2^14, the TLS plaintext maximum).
const MAX_RECORD: usize = 16384;

/// The DTLS termination of one port: an engine per wire peer.
pub struct DtlsTerminator {
    ctx: SslContext,
    sessions: DashMap<SocketAddr, PeerSession>,
    /// Decides which engine errors are worth a log line (a client can cause them at will).
    throttle: Throttle,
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
            .map_err(|e| anyhow::anyhow!("dtls: {cert} is not a readable PEM certificate: {e}"))?;
        let key_pem = std::fs::read(key)
            .map_err(|e| anyhow::anyhow!("dtls: cannot read the private key {key}: {e}"))?;
        let key = PKey::private_key_from_pem(&key_pem)
            .map_err(|e| anyhow::anyhow!("dtls: {key} is not a readable PEM private key: {e}"))?;
        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::dtls())?;
        builder.set_certificate(&cert)?;
        builder.set_private_key(&key)?;
        builder.check_private_key()?;
        Ok(Self::with_context(builder.build().into_context()))
    }

    /// A terminator around a ready server context (tests build their own).
    pub fn with_context(ctx: SslContext) -> Arc<Self> {
        Arc::new(Self {
            ctx,
            sessions: DashMap::new(),
            throttle: Throttle::default(),
        })
    }

    /// A fresh engine for a peer seen for the first time.
    fn new_session(&self) -> Option<PeerSession> {
        let mut ssl = Ssl::new(&self.ctx).ok()?;
        // `Ssl::new` sets no side: without this, the handshake is refused ("connection type not set").
        ssl.set_accept_state();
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
        let mut session = match self.sessions.entry(peer) {
            Entry::Occupied(e) => e.into_ref(),
            Entry::Vacant(e) => match self.new_session() {
                Some(s) => e.insert(s),
                None => {
                    if let Some(n) = self.throttle.note() {
                        tracing::warn!(errors = n, "DTLS: cannot start an engine for a new peer");
                    }
                    return Decrypted::empty();
                }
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
}
