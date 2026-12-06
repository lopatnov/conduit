//! The crypto seam of a listening port: DTLS termination (`dtls` feature) plugs in here, so the port
//! spec, the listen loop and the relay tasks stay transport-agnostic and compile without OpenSSL.
//!
//! A datagram proxy terminates DTLS on a socket it shares with every other client, so there is no
//! accept: the terminator keeps one engine per wire peer and drives it whole-datagram — every UDP
//! datagram in, every DTLS record out as its own datagram (a record never spans two datagrams).

use std::net::SocketAddr;
use std::time::Duration;

/// How long a port's crypto state may sit quiet when the site has no idle timeout: a dead peer's
/// engine must not live forever. The site's `idleTimeoutSecs` is used when it is set.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(60);

/// What one datagram from the wire decrypts to: the application records it carried (a handshake or
/// control datagram carries none) and the datagrams to write back to the same peer (the next handshake
/// flight, an alert, a cookie or an ack).
pub struct Decrypted {
    /// The application records of the datagram, each as it was sealed — one record per entry, never
    /// joined. A datagram that carries records A and B must reach the upstream as two datagrams: the
    /// framed protocol behind the proxy reads one message per datagram.
    pub records: Vec<Vec<u8>>,
    /// Datagrams to write back to the peer, in order.
    pub to_peer: Vec<Vec<u8>>,
}

impl Decrypted {
    /// A datagram that changed nothing and carries nothing.
    pub fn empty() -> Self {
        Self {
            records: Vec::new(),
            to_peer: Vec::new(),
        }
    }
}

/// The transport crypto of one listening port. `None` in the port spec means plaintext datagrams.
pub trait PortCrypto: Send + Sync {
    /// Feed one datagram from `peer` in; the peer's engine drives forward as far as it can.
    fn decrypt(&self, peer: SocketAddr, datagram: &[u8]) -> Decrypted;

    /// Seal one application datagram for `peer`: the datagrams to write to the wire. Empty when the
    /// peer has no engine (never finished its handshake, or its state was swept) — the datagram is
    /// dropped, at-most-once.
    fn encrypt(&self, peer: SocketAddr, payload: &[u8]) -> Vec<Vec<u8>>;

    /// Drop the state of peers that have gone quiet — a dead peer's engine must not live forever, and
    /// a swept peer simply renegotiates on its next datagram. `idle` is the site's `idleTimeoutSecs`;
    /// `None` (`0` = never) keeps a handshaken peer's state indefinitely, but engines that never
    /// finished their handshake are still dropped after a short grace: they are half-open addresses,
    /// not sessions, and a flood of forged first flights must not pin them.
    fn sweep(&self, idle: Option<Duration>);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// The seam's contract, checked without OpenSSL (the only real implementation lives behind the
    /// `dtls` feature): a plain type implements the trait, works as `Arc<dyn PortCrypto>` — which is
    /// what the port spec, the listen loop and the relay tasks hold — and honors the `Decrypted`
    /// shape the proxy relays by.
    struct Seal(&'static [u8]);

    impl PortCrypto for Seal {
        fn decrypt(&self, _peer: SocketAddr, datagram: &[u8]) -> Decrypted {
            Decrypted {
                records: vec![datagram.to_vec()],
                to_peer: vec![self.0.to_vec()],
            }
        }

        fn encrypt(&self, _peer: SocketAddr, payload: &[u8]) -> Vec<Vec<u8>> {
            vec![payload.to_vec()]
        }

        fn sweep(&self, _idle: Option<Duration>) {}
    }

    #[test]
    fn the_seam_works_without_openssl() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Arc<dyn PortCrypto>>();

        let port = Arc::new(Seal(b"flight")) as Arc<dyn PortCrypto>;
        let peer: SocketAddr = "127.0.0.1:4433".parse().unwrap();

        // A datagram decrypts to its payload plus the datagrams to write back to the peer.
        let out = port.decrypt(peer, b"query");
        assert_eq!(out.records, vec![b"query".to_vec()]);
        assert_eq!(out.to_peer, vec![b"flight".to_vec()]);

        // An application datagram seals for the wire, whole.
        assert_eq!(port.encrypt(peer, b"answer"), vec![b"answer".to_vec()]);

        // The sweep takes the site's idle timeout, or `None` when the site has none.
        port.sweep(Some(DEFAULT_IDLE));

        // The empty result is "this datagram changed nothing": no records, no write-back.
        let nothing = Decrypted::empty();
        assert!(nothing.records.is_empty());
        assert!(nothing.to_peer.is_empty());
    }
}
