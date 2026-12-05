//! How one `targets` entry of a passthrough site (`tcp.targets`, `udp.targets`) is read and validated.
//!
//! Both passthrough transports share the grammar: a target is a host with its own port, or — on a
//! port-range site — a bare host that is reached on the port the client used. The transports differ in
//! what they do with the address (connect a stream, send a datagram), not in how the entry is read, so
//! the grammar lives here once and each transport crate re-exports it under its own name.

use std::borrow::Cow;
use std::net::{Ipv6Addr, SocketAddr};

use crate::validation::ValidationError;

/// One `targets` entry of a passthrough site.
///
/// A target written with a port (`db:3306`, `[::1]:3306`) is always reached on that port. A bare host (`db`, `10.0.0.5`,
/// `[::1]`, `::1`) is reached on the port the client used, which is what lets one site with a port range
/// (`port: "5000-5010"`) stand in front of a backend that uses the same numbers, such as an FTP passive range, a set of
/// game-server ports or a DNS farm, without writing the same host once per port. It is only valid on a range site
/// (the transport's validator): on a single-port site a bare host would most likely be a forgotten port, so that stays
/// an error.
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

    /// The address to reach for a client that arrived on `client_port`. `None` for a bare host when that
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

/// The `targets` entries of one passthrough site, validated against the shared grammar: no URL scheme, every
/// entry parsable, a bare host only on a port-range site.
///
/// `proto` names the transport in the messages and in the error paths (`"tcp"`, `"udp"` — the paths become
/// `{at}.targets[i]`), `example_port` is the transport's well-known port in the fix-it text (`3306`, `53`), and
/// `client_verb` says what the client does on the range site (`"sent to"` for a datagram, `"connected to"` for a
/// stream).
pub fn validate_targets(
    proto: &str,
    targets: &[String],
    port_is_range: bool,
    example_port: &str,
    client_verb: &str,
    at: &str,
    errors: &mut Vec<ValidationError>,
) {
    let proto = proto.to_ascii_uppercase();
    for (i, t) in targets.iter().enumerate() {
        let at = format!("{at}.targets[{i}]");
        // Targets are "host:port" (or, on a port-range site, a bare host) — no URL scheme.
        if ["http://", "https://", "ws://", "wss://"]
            .iter()
            .any(|scheme| t.starts_with(scheme))
        {
            errors.push(ValidationError::new(
                at,
                format!("{proto} target \"{t}\" must be a plain host:port — no http:// prefix"),
            ));
            continue;
        }
        match Target::parse(t) {
            Some(target) if target.is_bare_host() && !port_is_range => {
                errors.push(ValidationError::new(
                    at,
                    format!(
                        "{proto} target \"{t}\" must include a port, e.g. \"host:{example_port}\". A host without a port \
                         is only for a site with a port range (port: \"5000-5010\"), where it is reached on the port the \
                         client {client_verb}"
                    ),
                ));
            }
            Some(_) => {}
            None => errors.push(ValidationError::new(
                at,
                if port_is_range {
                    format!(
                        "{proto} target \"{t}\" must be \"host:{example_port}\" (or \"[::1]:{example_port}\" for IPv6), \
                         or a host alone (\"host\", \"[::1]\") to use the port the client {client_verb}"
                    )
                } else {
                    format!(
                        "{proto} target \"{t}\" must include a port, e.g. \"host:{example_port}\" \
                         or \"[::1]:{example_port}\" for IPv6"
                    )
                },
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_with_a_port_is_fixed() {
        for t in [
            "svc:80",
            "10.0.0.5:123",
            "[::1]:53",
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
            ("svc", "svc:5003"),
            ("svc.internal", "svc.internal:5003"),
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
            "svc :80",
            "svc:",
            ":80",
            "80",
            "[::1",
            "[svc]",
            "[svc]:80",
            "http://svc:80",
            "svc/x",
            "svc:99999",
            "svc:+80",
            "[::1]:+80",
            "+80",
            "-80",
            ".svc",
            "_svc",
            "%$#",
            "svc\0",
            "svc\x1b:80",
            "a:b:80",
            "svc:80x",
            "svc]",
            "s]c",
        ] {
            // A lone number (or one with a sign, or junk that does not start like a DNS label) is not a host; a colon
            // splits a host from its port only once.
            assert!(Target::parse(t).is_none(), "{t:?}");
        }
    }

    fn grammar_errors(targets: &[&str], port_is_range: bool) -> Vec<ValidationError> {
        let targets: Vec<String> = targets.iter().map(|t| (*t).to_owned()).collect();
        let mut errors = Vec::new();
        validate_targets(
            "tcp",
            &targets,
            port_is_range,
            "3306",
            "connected to",
            "sites[0]",
            &mut errors,
        );
        errors
    }

    #[test]
    fn a_bare_host_is_only_valid_on_a_range_site() {
        let e = grammar_errors(&["db"], false);
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].path, "sites[0].targets[0]");
        assert!(
            e[0].message.contains("only for a site with a port range"),
            "{e:?}"
        );
        assert!(
            e[0].message.contains("the port the client connected to"),
            "{e:?}"
        );
        assert!(grammar_errors(&["db"], true).is_empty());
    }

    #[test]
    fn a_url_scheme_is_refused_and_the_message_names_the_transport() {
        let e = grammar_errors(&["http://db:3306"], false);
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].message.contains("TCP target"), "{e:?}");
        assert!(e[0].message.contains("plain host:port"), "{e:?}");
    }

    #[test]
    fn an_unparsable_target_is_refused_with_the_fix_for_the_site_kind() {
        let e = grammar_errors(&["53"], false);
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(
            e[0].message
                .contains("must include a port, e.g. \"host:3306\""),
            "{e:?}"
        );
        let e = grammar_errors(&["53"], true);
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].message.contains("or a host alone"), "{e:?}");
    }
}
