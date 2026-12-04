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

/// What one datagram from the wire decrypts to: the application payload it carried (a handshake or
/// control datagram carries none) and the datagrams to write back to the same peer (the next handshake
/// flight, an alert, a cookie or an ack).
pub struct Decrypted {
    /// The application payload of the datagram, if it carried one.
    pub payload: Option<Vec<u8>>,
    /// Datagrams to write back to the peer, in order.
    pub to_peer: Vec<Vec<u8>>,
}

impl Decrypted {
    /// A datagram that changed nothing and carries nothing.
    pub fn empty() -> Self {
        Self {
            payload: None,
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

    /// Drop the state of peers that have been quiet past `idle` — a dead peer's engine must not live
    /// forever, and a swept peer simply renegotiates on its next datagram.
    fn sweep(&self, idle: Duration);
}
