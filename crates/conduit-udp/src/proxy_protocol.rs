//! The PROXY protocol v2 header at the start of a UDP datagram (issue #757).
//!
//! Over a datagram protocol the load balancer prepends the header to **every** datagram (the spec's DGRAM
//! rule), so a site with `proxyProtocol` requires a valid header on each one: a datagram without one — or from
//! an address that is not a trusted source — is dropped before a byte of it reaches an upstream. There is no
//! v1 over datagrams: the text form is defined for streams only. A truncated or declared-too-long header
//! cannot wait for more bytes the way a stream's would (a datagram is atomic), so it is refused outright.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// The fixed 12-byte signature of a v2 header.
pub const V2_SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";

/// What a header says about the datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Header {
    /// No client address: a health check of the load balancer itself (v2 `LOCAL`), or an address family or
    /// transport that names no endpoint. Keep the address of the socket.
    Local,
    /// The client (`source`) and the address it sent to (`destination`).
    Proxy {
        source: SocketAddr,
        destination: SocketAddr,
    },
}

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
    let (version, command) = (buf[12] >> 4, buf[12] & 0x0f);
    if version != 2 {
        return Err(Error::Invalid("v2 header has a version other than 2"));
    }
    if command > 1 {
        return Err(Error::Invalid(
            "v2 header has a command other than LOCAL or PROXY",
        ));
    }
    let (family, protocol) = (buf[13] >> 4, buf[13] & 0x0f);
    let declared = usize::from(u16::from_be_bytes([buf[14], buf[15]]));
    let total = 16 + declared;
    if total > max {
        return Err(Error::TooLong);
    }
    if buf.len() < total {
        // A stream would wait for the rest; a datagram is atomic, so this one is broken.
        return Err(Error::Invalid(
            "the datagram is shorter than its header declares",
        ));
    }
    let body = &buf[16..total];
    let header = if command == 0 {
        // LOCAL: the address block and the TLVs are ignored, whatever they hold.
        Header::Local
    } else {
        // PROXY. Over a datagram listener only a datagram (or unspecified) transport makes sense; a stream
        // header is the load balancer misconfiguring its UDP farm. The transport values above DGRAM are
        // reserved: the spec requires the receiver to reject them (a receiver that ignores them would
        // mis-parse whatever a future spec puts in the address block).
        if protocol == 1 {
            return Err(Error::Invalid(
                "v2 header is for a stream transport, not a datagram",
            ));
        }
        if protocol > 2 {
            return Err(Error::Invalid("v2 header uses a reserved transport value"));
        }
        match family {
            // UNSPEC: the receiver ignores whatever the block holds and uses the address of the socket.
            0 => Header::Local,
            // An IP family with an UNSPEC transport (`0x10`, `0x20`) names no endpoint: the spec lets the
            // receiver use the address of the socket, so the advertised endpoints are not believed.
            1 | 2 if protocol == 0 => Header::Local,
            1 => {
                let (addresses, tlvs) = split_block(body, 12)?;
                check_tlvs(tlvs)?;
                let ip = |o: &[u8]| IpAddr::V4(Ipv4Addr::new(o[0], o[1], o[2], o[3]));
                Header::Proxy {
                    source: canonical(SocketAddr::new(
                        ip(&addresses[0..4]),
                        u16::from_be_bytes([addresses[8], addresses[9]]),
                    )),
                    destination: canonical(SocketAddr::new(
                        ip(&addresses[4..8]),
                        u16::from_be_bytes([addresses[10], addresses[11]]),
                    )),
                }
            }
            2 => {
                let (addresses, tlvs) = split_block(body, 36)?;
                check_tlvs(tlvs)?;
                let ip = |o: &[u8]| {
                    let mut b = [0u8; 16];
                    b.copy_from_slice(o);
                    IpAddr::V6(Ipv6Addr::from(b))
                };
                Header::Proxy {
                    source: canonical(SocketAddr::new(
                        ip(&addresses[0..16]),
                        u16::from_be_bytes([addresses[32], addresses[33]]),
                    )),
                    destination: canonical(SocketAddr::new(
                        ip(&addresses[16..32]),
                        u16::from_be_bytes([addresses[34], addresses[35]]),
                    )),
                }
            }
            // UNIX (two 108-byte socket paths): not an IP address Conduit can use, but the TLVs after them are still checked.
            3 => {
                let (_, tlvs) = split_block(body, 216)?;
                check_tlvs(tlvs)?;
                Header::Local
            }
            _ => return Err(Error::Invalid("v2 header has an unknown address family")),
        }
    };
    Ok(ParsedDatagram {
        header,
        payload: &buf[total..],
    })
}

/// The address block of `size` bytes at the start of a v2 body, and the TLVs after it.
fn split_block(body: &[u8], size: usize) -> Result<(&[u8], &[u8]), Error> {
    if body.len() < size {
        return Err(Error::Invalid(
            "v2 address block is shorter than its family needs",
        ));
    }
    Ok(body.split_at(size))
}

/// The TLVs of a v2 header (`type: u8, length: u16, value`) must tile `tlvs` exactly. The values are not read.
fn check_tlvs(mut tlvs: &[u8]) -> Result<(), Error> {
    while !tlvs.is_empty() {
        if tlvs.len() < 3 {
            return Err(Error::Invalid("v2 TLV is cut short"));
        }
        let len = usize::from(u16::from_be_bytes([tlvs[1], tlvs[2]]));
        if tlvs.len() < 3 + len {
            return Err(Error::Invalid("v2 TLV is longer than the header"));
        }
        tlvs = &tlvs[3 + len..];
    }
    Ok(())
}

/// An IPv4-mapped IPv6 address as the IPv4 address it carries.
fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// The PROXY protocol policy of one site, as its relay tasks read it: the addresses or CIDRs whose header is
/// believed, and the cap on the header of one datagram. The server maps the site's `proxyProtocol` block onto
/// this when it builds the port (the cap default lives with the block's own config).
#[derive(Clone)]
pub struct ProxyPolicy {
    pub trusted_sources: Vec<String>,
    pub max_header_bytes: usize,
}

impl ProxyPolicy {
    /// `true` when the header of a datagram from `peer` is believed.
    pub fn trusts(&self, peer: &IpAddr) -> bool {
        self.trusted_sources
            .iter()
            .any(|rule| conduit_config_core::cidr::matches_rule(peer, rule))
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
