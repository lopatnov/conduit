//! How one `tcp.targets` entry is read: a host with its own port, or (on a port-range site) a host alone.

use std::borrow::Cow;
use std::net::{Ipv6Addr, SocketAddr};

/// One `tcp.targets` entry.
///
/// A target written with a port (`db:3306`, `[::1]:3306`) is always reached on that port. A bare host (`db`, `10.0.0.5`,
/// `[::1]`, `::1`) is reached on the port the client connected to, which is what lets one `tcp` site with a port range
/// (`port: "5000-5010"`) stand in front of a backend that uses the same numbers, such as an FTP passive range or a set of
/// game-server ports, without writing the same host once per port. It is only valid on a range site (`validate_tcp`):
/// on a single-port site a bare host would most likely be a forgotten port, so that stays an error.
#[derive(Debug, PartialEq, Eq)]
pub enum Target<'a> {
    /// `host:port`: always this address.
    Fixed(&'a str),
    /// A host without a port, as it goes in front of `:port` (an IPv6 address comes bracketed).
    SamePort(Cow<'a, str>),
}

impl<'a> Target<'a> {
    /// Reads `target`, or `None` when it is neither `host:port` nor a bare host.
    pub fn parse(target: &'a str) -> Option<Self> {
        if target.is_empty()
            || target.contains(|c: char| c.is_whitespace() || c.is_control())
            || target.contains('/')
        {
            return None;
        }
        // Before the `host:port` test: `::1` also splits at its last colon, but it is an address, not a host and a port.
        if target.parse::<Ipv6Addr>().is_ok() {
            return Some(Self::SamePort(Cow::Owned(format!("[{target}]"))));
        }
        if target.parse::<SocketAddr>().is_ok() {
            return Some(Self::Fixed(target));
        }
        if let Some(inner) = target.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            return inner
                .parse::<Ipv6Addr>()
                .ok()
                .map(|_| Self::SamePort(Cow::Borrowed(target)));
        }
        match target.rsplit_once(':') {
            // A host holds no colon or bracket here: an IPv6 address with a port was taken above, and a bare one is not
            // split at its last colon.
            Some((host, port)) => (!host.is_empty()
                && !host.contains([':', '[', ']'])
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok())
            .then_some(Self::Fixed(target)),
            // All digits is a port without its host, not a host; so is a sign-prefixed one (`+80`, refused like the
            // fixed form refuses `db:+80`): a bare host starts like a DNS label does, with a letter or a digit. A
            // bracket here (no colon, no parsed IPv6 address before it) is a broken bracket form, refused the same way.
            None => (target.starts_with(|c: char| c.is_ascii_alphanumeric())
                && !target.bytes().all(|b| b.is_ascii_digit())
                && !target.contains(['[', ']']))
            .then_some(Self::SamePort(Cow::Borrowed(target))),
        }
    }

    /// The address to connect to for a client that reached the site on `client_port`. `None` for a bare host when that
    /// port is unknown (a client that came in on a socket with no port).
    pub fn address(&self, client_port: Option<u16>) -> Option<Cow<'a, str>> {
        match self {
            Self::Fixed(addr) => Some(Cow::Borrowed(addr)),
            Self::SamePort(host) => client_port.map(|port| Cow::Owned(format!("{host}:{port}"))),
        }
    }

    /// `true` for a bare host.
    pub fn is_bare_host(&self) -> bool {
        matches!(self, Self::SamePort(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_with_a_port_is_fixed() {
        for t in [
            "db:3306",
            "10.0.0.5:21",
            "[::1]:3306",
            "127.0.0.1:1",
            "[2001:db8::1]:80",
        ] {
            assert_eq!(Target::parse(t), Some(Target::Fixed(t)), "{t}");
            assert_eq!(
                Target::parse(t).unwrap().address(Some(9999)).as_deref(),
                Some(t),
                "{t}: its own port wins"
            );
            assert_eq!(
                Target::parse(t).unwrap().address(None).as_deref(),
                Some(t),
                "{t}: it needs no client port"
            );
        }
    }

    #[test]
    fn a_bare_host_takes_the_client_port() {
        let cases = [
            ("db", "db:5003"),
            ("db.internal", "db.internal:5003"),
            ("10.0.0.5", "10.0.0.5:5003"),
            ("[::1]", "[::1]:5003"),
            ("::1", "[::1]:5003"),
            ("2001:db8::1", "[2001:db8::1]:5003"),
        ];
        for (t, want) in cases {
            let parsed = Target::parse(t).unwrap_or_else(|| panic!("{t} parses"));
            assert!(parsed.is_bare_host(), "{t}");
            assert_eq!(parsed.address(Some(5003)).as_deref(), Some(want), "{t}");
            assert_eq!(
                parsed.address(None),
                None,
                "{t}: no client port, no address"
            );
        }
    }

    #[test]
    fn what_is_neither_is_refused() {
        for t in [
            "",
            " ",
            "db :80",
            "db:",
            ":80",
            "3306",
            "[::1",
            "[db]",
            "[db]:80",
            "http://db:80",
            "db/x",
            "db:99999",
            "db:+80",
            "[::1]:+80",
            "+80",
            "-80",
            ".db",
            "_db",
            "%$#",
            "db\0",
            "db\x1b:80",
            "a:b:80",
            "db:80x",
            "db]",
            "d]b",
        ] {
            // A lone number (or one with a sign, or junk that does not start like a DNS label) is not a host; a colon
            // splits a host from its port only once.
            assert!(Target::parse(t).is_none(), "{t:?}");
        }
    }
}
