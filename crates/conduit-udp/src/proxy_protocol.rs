//! The PROXY protocol v2 header at the start of a UDP datagram (issue #757).
//!
//! Over a datagram protocol the load balancer prepends the header to **every** datagram (the spec's DGRAM
//! rule), so a site with `proxyProtocol` requires a valid header on each one: a datagram without one — or from
//! an address that is not a trusted source — is dropped before a byte of it reaches an upstream. There is no
//! v1 over datagrams: the text form is defined for streams only. A truncated or declared-too-long header
//! cannot wait for more bytes the way a stream's would (a datagram is atomic), so it is refused outright.
//!
//! The v2 checks themselves are one copy for both passthrough transports
//! ([`conduit_config_core::proxy_protocol`]); what is UDP's own is the front door: a datagram cannot wait
//! for the bytes its header declares, and only a datagram (or unspecified) transport is accepted.

use std::net::IpAddr;

use conduit_config_core::proxy_protocol::{parse_endpoints, parse_prefix, V2Error};

pub use conduit_config_core::proxy_protocol::{Header, V2_SIGNATURE};

/// A header at the start of a datagram: what it says and what payload follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedDatagram<'a> {
    pub header: Header,
    pub payload: &'a [u8],
}

/// Why a datagram does not carry a usable header; all of them drop the datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The bytes do not start a PROXY protocol header.
    NotProxyProtocol,
    /// A header that breaks the specification (the text says how).
    Invalid(&'static str),
    /// A header longer than the site's cap.
    TooLong,
}

/// Parse the header at the start of `buf` (a whole datagram). `max` caps the header, TLVs included.
pub fn parse_datagram(buf: &[u8], max: usize) -> Result<ParsedDatagram<'_>, Error> {
    if buf.len() < 16 || buf[..12] != V2_SIGNATURE {
        return Err(Error::NotProxyProtocol);
    }
    let prefix = parse_prefix(buf, max).map_err(v2_error)?;
    if buf.len() < prefix.total {
        // A stream would wait for the rest; a datagram is atomic, so this one is broken.
        return Err(Error::Invalid(
            "the datagram is shorter than its header declares",
        ));
    }
    let payload = &buf[prefix.total..];
    if prefix.command == 0 {
        // LOCAL: the address block and the TLVs are ignored, whatever they hold.
        return Ok(ParsedDatagram {
            header: Header::Local,
            payload,
        });
    }
    // PROXY. Over a datagram listener only a datagram (or unspecified) transport makes sense; a stream
    // header is the load balancer misconfiguring its UDP farm. The transport values above DGRAM are
    // reserved: the spec requires the receiver to reject them (a receiver that ignores them would
    // mis-parse whatever a future spec puts in the address block).
    if prefix.protocol == 1 {
        return Err(Error::Invalid(
            "v2 header is for a stream transport, not a datagram",
        ));
    }
    if prefix.protocol > 2 {
        return Err(Error::Invalid("v2 header uses a reserved transport value"));
    }
    let header = parse_endpoints(prefix.family, prefix.protocol, &buf[16..prefix.total])
        .map_err(v2_error)?;
    Ok(ParsedDatagram {
        header,
        payload,
    })
}

/// Map the shared v2 checks onto this module's error shape (the transport-specific refusals above never
/// pass a `NotV2` through: the datagram check above has already routed on the signature and the 16 bytes).
fn v2_error(e: V2Error) -> Error {
    match e {
        V2Error::NotV2 => Error::NotProxyProtocol,
        V2Error::Invalid(why) => Error::Invalid(why),
        V2Error::TooLong => Error::TooLong,
    }
}

/// The PROXY protocol policy of one site, as its relay tasks read it: the addresses or CIDRs whose header is
/// believed — parsed once, when the port is built (`trusts` runs on every datagram, so the rules are held in
/// their parsed [`conduit_config_core::cidr::Rule`] form, not re-read from their strings there) — and the cap
/// on the header of one datagram. The server maps the site's `proxyProtocol` block onto this when it builds
/// the port (the cap default lives with the block's own config).
#[derive(Clone)]
pub struct ProxyPolicy {
    trusted: Vec<conduit_config_core::cidr::Rule>,
    pub max_header_bytes: usize,
}

impl ProxyPolicy {
    /// The policy for `trusted_sources` (an invalid rule matches nothing, exactly what
    /// [`conduit_config_core::cidr::matches_rule`] answers for one) and the header cap.
    pub fn new(trusted_sources: Vec<String>, max_header_bytes: usize) -> Self {
        Self {
            trusted: trusted_sources
                .iter()
                .filter_map(|rule| conduit_config_core::cidr::Rule::parse(rule))
                .collect(),
            max_header_bytes,
        }
    }

    /// `true` when the header of a datagram from `peer` is believed.
    pub fn trusts(&self, peer: &IpAddr) -> bool {
        self.trusted.iter().any(|rule| rule.matches(peer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A v2 header around a `body` of `declared` bytes, with version/command/family/protocol bytes of our own.
    fn v2(command: u8, fam_proto: u8, body: &[u8]) -> Vec<u8> {
        let mut out = V2_SIGNATURE.to_vec();
        out.push(0x20 | command);
        out.push(fam_proto);
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn v4_block() -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&[192, 0, 2, 1]); // source
        body.extend_from_slice(&[10, 0, 0, 5]); // destination
        body.extend_from_slice(&5000u16.to_be_bytes());
        body.extend_from_slice(&53u16.to_be_bytes());
        body
    }

    #[test]
    fn a_datagram_header_precedes_the_payload() {
        let datagram = v2(1, 0x12, &v4_block()); // PROXY, INET+DGRAM
        let parsed = parse_datagram(&datagram, 4096).unwrap();
        assert_eq!(
            parsed.header,
            Header::Proxy {
                source: "192.0.2.1:5000".parse().unwrap(),
                destination: "10.0.0.5:53".parse().unwrap()
            }
        );
        assert_eq!(parsed.payload, &datagram[16 + 12..]);
    }

    #[test]
    fn the_payload_of_a_header_with_tlvs_is_what_follows_them() {
        let mut body = v4_block();
        // One TLV (type 0x04 = NOOP, no value).
        body.extend_from_slice(&[0x04, 0, 0]);
        let datagram = v2(1, 0x12, &body);
        let parsed = parse_datagram(&datagram, 4096).unwrap();
        assert_eq!(parsed.payload, &datagram[16 + 12 + 3..]);
    }

    #[test]
    fn a_health_check_is_local_and_keeps_whatever_it_carries() {
        // A LOCAL header names no endpoint: its address block is empty and the probe payload follows it.
        let mut datagram = v2(0, 0x00, &[]);
        datagram.extend_from_slice(&[1, 2, 3]);
        let parsed = parse_datagram(&datagram, 4096).unwrap();
        assert_eq!(parsed.header, Header::Local);
        assert_eq!(parsed.payload, &[1, 2, 3]);
    }

    #[test]
    fn an_unspec_family_or_transport_keeps_the_socket_address() {
        // The family is the high nibble, the transport the low one: UNSPEC (0) in either nibble names no
        // endpoint, so the address of the socket is kept. A STREAM transport is refused before that (below).
        for fam_proto in [0x00, 0x10, 0x20] {
            let datagram = v2(1, fam_proto, &[]);
            let parsed = parse_datagram(&datagram, 4096).unwrap();
            assert_eq!(parsed.header, Header::Local, "{fam_proto:#04x}");
        }
    }

    #[test]
    fn a_stream_header_is_a_misconfigured_load_balancer_and_is_refused() {
        let err = parse_datagram(&v2(1, 0x11, &v4_block()), 4096).unwrap_err();
        assert_eq!(
            err,
            Error::Invalid("v2 header is for a stream transport, not a datagram")
        );
    }

    #[test]
    fn ipv6_addresses_parse_and_mapped_ones_come_out_canonical() {
        let mut body = Vec::new();
        body.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        body.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        body.extend_from_slice(&5000u16.to_be_bytes());
        body.extend_from_slice(&53u16.to_be_bytes());
        let datagram = v2(1, 0x22, &body);
        let parsed = parse_datagram(&datagram, 4096).unwrap();
        assert_eq!(
            parsed.header,
            Header::Proxy {
                source: "[2001:db8::1]:5000".parse().unwrap(),
                destination: "[2001:db8::2]:53".parse().unwrap()
            }
        );
        // An IPv4-mapped source is the IPv4 address it carries.
        let mut mapped = Vec::new();
        mapped.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 192, 0, 2, 9]);
        mapped.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 0, 5]);
        mapped.extend_from_slice(&5000u16.to_be_bytes());
        mapped.extend_from_slice(&53u16.to_be_bytes());
        let datagram = v2(1, 0x22, &mapped);
        let parsed = parse_datagram(&datagram, 4096).unwrap();
        assert_eq!(
            parsed.header,
            Header::Proxy {
                source: "192.0.2.9:5000".parse().unwrap(),
                destination: "10.0.0.5:53".parse().unwrap()
            }
        );
    }

    #[test]
    fn what_is_not_a_header_at_all_is_refused_as_such() {
        for datagram in [
            &b"hello"[..],
            &b"\r\n\r\n\0\r\nQUIT"[..], // the signature, cut short
            &b""[..],
            &b"\r\n\r\n\0\r\nQUIT\x00 extra bytes but no 16 yet"[..],
        ] {
            assert_eq!(
                parse_datagram(datagram, 4096).unwrap_err(),
                Error::NotProxyProtocol,
                "{datagram:?}"
            );
        }
    }

    #[test]
    fn a_broken_or_oversized_header_is_refused() {
        // A datagram shorter than its own header declares.
        let mut datagram = v2(1, 0x12, &v4_block());
        datagram.truncate(20);
        assert!(matches!(
            parse_datagram(&datagram, 4096),
            Err(Error::Invalid(_))
        ));
        // A v1 text header is not a datagram header.
        assert_eq!(
            parse_datagram(b"PROXY TCP4 192.0.2.1 10.0.0.5 5000 53\r\n", 4096).unwrap_err(),
            Error::NotProxyProtocol
        );
        // A header longer than the cap.
        let long = v2(1, 0x12, &vec![0u8; 5000]);
        assert_eq!(parse_datagram(&long, 4096).unwrap_err(), Error::TooLong);
        // A TLV that does not tile the header.
        let mut bad_tlv = v4_block();
        bad_tlv.extend_from_slice(&[0x04, 0, 5, 1]); // declares 5 value bytes, holds 1
        assert!(matches!(
            parse_datagram(&v2(1, 0x12, &bad_tlv), 4096),
            Err(Error::Invalid(_))
        ));
        // A version other than 2.
        let mut wrong_version = v2(1, 0x12, &v4_block());
        wrong_version[12] = 0x10 | 1;
        assert_eq!(
            parse_datagram(&wrong_version, 4096).unwrap_err(),
            Error::Invalid("v2 header has a version other than 2")
        );
    }
}
