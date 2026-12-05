//! The core of the PROXY protocol v2 binary header (HAProxy `proxy-protocol.txt`), one copy for both
//! passthrough transports: the TCP parser (`conduit-tcp`) reads it from the start of a stream, the UDP
//! parser (`conduit-udp`) from the start of a datagram, and the specification checks they both make —
//! the signature and the fixed 16-byte prefix, the address block and the TLV tiling, the address
//! extraction — live here once. The front doors stay per transport, because the transports differ in
//! what an unfinished header means: a stream can wait for more bytes (`Incomplete`), a datagram is
//! atomic and is refused outright; and each refuses the transports the other accepts. Both re-export
//! [`Header`] and [`V2_SIGNATURE`] under their historical paths.
//!
//! The placement follows the target grammar's (`conduit_config_core::target`): the one copy two
//! proxies share, in the layer-0 crate.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// `\r\n\r\n\0\r\nQUIT\n`, the first 12 bytes of a v2 header.
pub const V2_SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";

/// What a header says about the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Header {
    /// No client address: a health check of the load balancer itself (v2 `LOCAL`, v1 `UNKNOWN`), or an
    /// address family or transport that names no endpoint. Keep the address of the socket.
    Local,
    /// The client (`source`) and the address it connected to or sent to (`destination`).
    Proxy {
        source: SocketAddr,
        destination: SocketAddr,
    },
}

/// Why a v2 header is not usable; every transport maps these onto its own error shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V2Error {
    /// The bytes do not start a v2 header.
    NotV2,
    /// A header that breaks the specification (the text says how).
    Invalid(&'static str),
    /// A header longer than the caller's cap.
    TooLong,
}

/// The fields of the fixed 16-byte v2 prefix that a transport's own rule reads: the command
/// (`0` = `LOCAL`, `1` = `PROXY`), the address family and transport nibbles, and the header's whole
/// length (`16 + declared`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2Prefix {
    pub command: u8,
    pub family: u8,
    pub protocol: u8,
    pub total: usize,
}

/// Parse the fixed 16-byte prefix of a v2 header: the signature, the version and the command, and the
/// declared length against the caller's cap. `buf` must hold at least the 16 bytes (what a shorter
/// buffer means is the caller's rule — a stream waits, a datagram is refused); whether the bytes past
/// the prefix have arrived is the caller's check too.
pub fn parse_prefix(buf: &[u8], max: usize) -> Result<V2Prefix, V2Error> {
    if buf.len() < 16 || buf[..12] != V2_SIGNATURE {
        return Err(V2Error::NotV2);
    }
    let (version, command) = (buf[12] >> 4, buf[12] & 0x0f);
    if version != 2 {
        return Err(V2Error::Invalid("v2 header has a version other than 2"));
    }
    if command > 1 {
        return Err(V2Error::Invalid(
            "v2 header has a command other than LOCAL or PROXY",
        ));
    }
    let (family, protocol) = (buf[13] >> 4, buf[13] & 0x0f);
    let declared = usize::from(u16::from_be_bytes([buf[14], buf[15]]));
    let total = 16 + declared;
    if total > max {
        return Err(V2Error::TooLong);
    }
    Ok(V2Prefix {
        command,
        family,
        protocol,
        total,
    })
}

/// The [`Header`] of a `PROXY` command: the endpoint the family names, or [`Header::Local`] for the
/// families and transports that name none. `body` is the header's address block and TLVs (the caller
/// has already cut it at the declared length); the TLVs must tile it exactly and are then ignored.
/// The caller has already refused the transports it does not accept, so `protocol` here only decides
/// whether an IP family with an UNSPEC transport keeps the socket address (the spec lets the receiver
/// use the real endpoint addresses in that case).
pub fn parse_endpoints(family: u8, protocol: u8, body: &[u8]) -> Result<Header, V2Error> {
    match family {
        // UNSPEC: the receiver ignores whatever the block holds and uses the address of the socket.
        0 => Ok(Header::Local),
        // An IP family with an UNSPEC transport (`0x10`, `0x20`) names no endpoint: the spec lets the
        // receiver use the address of the socket, so the advertised endpoints are not believed.
        1 | 2 if protocol == 0 => Ok(Header::Local),
        1 => {
            let (addresses, tlvs) = split_block(body, 12)?;
            check_tlvs(tlvs)?;
            let ip = |o: &[u8]| IpAddr::V4(Ipv4Addr::new(o[0], o[1], o[2], o[3]));
            Ok(Header::Proxy {
                source: canonical(SocketAddr::new(
                    ip(&addresses[0..4]),
                    u16::from_be_bytes([addresses[8], addresses[9]]),
                )),
                destination: canonical(SocketAddr::new(
                    ip(&addresses[4..8]),
                    u16::from_be_bytes([addresses[10], addresses[11]]),
                )),
            })
        }
        2 => {
            let (addresses, tlvs) = split_block(body, 36)?;
            check_tlvs(tlvs)?;
            let ip = |o: &[u8]| {
                let mut b = [0u8; 16];
                b.copy_from_slice(o);
                IpAddr::V6(Ipv6Addr::from(b))
            };
            Ok(Header::Proxy {
                source: canonical(SocketAddr::new(
                    ip(&addresses[0..16]),
                    u16::from_be_bytes([addresses[32], addresses[33]]),
                )),
                destination: canonical(SocketAddr::new(
                    ip(&addresses[16..32]),
                    u16::from_be_bytes([addresses[34], addresses[35]]),
                )),
            })
        }
        // UNIX (two 108-byte socket paths): not an IP address Conduit can use, but the TLVs after them are still checked.
        3 => {
            let (_, tlvs) = split_block(body, 216)?;
            check_tlvs(tlvs)?;
            Ok(Header::Local)
        }
        _ => Err(V2Error::Invalid("v2 header has an unknown address family")),
    }
}

/// The address block of `size` bytes at the start of a v2 body, and the TLVs after it.
fn split_block(body: &[u8], size: usize) -> Result<(&[u8], &[u8]), V2Error> {
    if body.len() < size {
        return Err(V2Error::Invalid(
            "v2 address block is shorter than its family needs",
        ));
    }
    Ok(body.split_at(size))
}

/// The TLVs of a v2 header (`type: u8, length: u16, value`) must tile `tlvs` exactly. The values are not read.
fn check_tlvs(mut tlvs: &[u8]) -> Result<(), V2Error> {
    while !tlvs.is_empty() {
        if tlvs.len() < 3 {
            return Err(V2Error::Invalid("v2 TLV is cut short"));
        }
        let len = usize::from(u16::from_be_bytes([tlvs[1], tlvs[2]]));
        if tlvs.len() < 3 + len {
            return Err(V2Error::Invalid("v2 TLV is longer than the header"));
        }
        tlvs = &tlvs[3 + len..];
    }
    Ok(())
}

/// An IPv4-mapped IPv6 address as the IPv4 address it carries. Shared because the v2 core applies it
/// inside [`parse_endpoints`], and the v1 text parser (`conduit-tcp`) canonicalizes the endpoints it
/// parses itself.
pub fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixed 16-byte prefix for a `command` and a packed family/transport byte, declaring `declared`.
    fn prefix(command: u8, fam_proto: u8, declared: u16) -> Vec<u8> {
        let mut out = V2_SIGNATURE.to_vec();
        out.push(0x20 | command);
        out.push(fam_proto);
        out.extend_from_slice(&declared.to_be_bytes());
        out
    }

    /// The address block of a v4 `PROXY` header: the client 192.0.2.1:5000 sent to 10.0.0.5:53.
    fn v4_body() -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&[192, 0, 2, 1]);
        body.extend_from_slice(&[10, 0, 0, 5]);
        body.extend_from_slice(&5000u16.to_be_bytes());
        body.extend_from_slice(&53u16.to_be_bytes());
        body
    }

    #[test]
    fn the_prefix_reads_the_nibbles_and_the_declared_length() {
        let buf = prefix(1, 0x12, 12);
        let p = parse_prefix(&buf, 4096).unwrap();
        assert_eq!((p.command, p.family, p.protocol, p.total), (1, 1, 2, 28));
    }

    #[test]
    fn a_prefix_that_breaks_the_spec_is_refused() {
        // Not the signature at all.
        assert_eq!(
            parse_prefix(b"GET / HTTP/1.1\r\n", 4096),
            Err(V2Error::NotV2)
        );
        // A version other than 2, a command other than LOCAL or PROXY.
        let mut wrong_version = prefix(1, 0x12, 12);
        wrong_version[12] = 0x10 | 1;
        assert_eq!(
            parse_prefix(&wrong_version, 4096),
            Err(V2Error::Invalid("v2 header has a version other than 2"))
        );
        let mut bad_command = prefix(1, 0x12, 12);
        bad_command[12] = 0x20 | 2;
        assert_eq!(
            parse_prefix(&bad_command, 4096),
            Err(V2Error::Invalid(
                "v2 header has a command other than LOCAL or PROXY"
            ))
        );
        // A header longer than the cap, and the cap itself: one over refuses, exactly at it passes.
        assert_eq!(
            parse_prefix(&prefix(1, 0x12, 4081), 4096),
            Err(V2Error::TooLong)
        );
        assert!(parse_prefix(&prefix(1, 0x12, 4080), 4096).is_ok());
    }

    #[test]
    fn the_endpoints_of_both_ip_families_come_out_canonical() {
        let mut body = v4_body();
        body.extend_from_slice(&[0x04, 0, 0]); // one NOOP TLV
        assert_eq!(
            parse_endpoints(1, 2, &body),
            Ok(Header::Proxy {
                source: "192.0.2.1:5000".parse().unwrap(),
                destination: "10.0.0.5:53".parse().unwrap()
            })
        );
        let mut v6 = Vec::new();
        v6.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        // The destination as an IPv4-mapped IPv6 address: it comes out as the IPv4 address it carries.
        v6.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 0, 5]);
        v6.extend_from_slice(&5000u16.to_be_bytes());
        v6.extend_from_slice(&53u16.to_be_bytes());
        assert_eq!(
            parse_endpoints(2, 2, &v6),
            Ok(Header::Proxy {
                source: "[2001:db8::1]:5000".parse().unwrap(),
                destination: "10.0.0.5:53".parse().unwrap()
            })
        );
    }

    #[test]
    fn families_and_transports_that_name_no_endpoint_are_local() {
        assert_eq!(parse_endpoints(0, 2, &[]), Ok(Header::Local));
        // An IP family with an UNSPEC transport: the block is not read, the header is Local.
        assert_eq!(parse_endpoints(1, 0, &v4_body()), Ok(Header::Local));
        assert_eq!(parse_endpoints(2, 0, &[0u8; 36]), Ok(Header::Local));
        // UNIX: two 108-byte paths, no IP address Conduit can use; the TLVs after them are checked.
        let mut unix = vec![0u8; 216];
        unix.extend_from_slice(&[0x04, 0, 0]);
        assert_eq!(parse_endpoints(3, 2, &unix), Ok(Header::Local));
    }

    #[test]
    fn a_block_shorter_than_its_family_needs_and_a_bad_tlv_are_refused() {
        assert_eq!(
            parse_endpoints(1, 2, &v4_body()[..11]),
            Err(V2Error::Invalid(
                "v2 address block is shorter than its family needs"
            ))
        );
        // A TLV that does not tile the body.
        let mut bad_tlv = v4_body();
        bad_tlv.extend_from_slice(&[0x04, 0, 5, 1]); // declares 5 value bytes, holds 1
        assert!(matches!(
            parse_endpoints(1, 2, &bad_tlv),
            Err(V2Error::Invalid(_))
        ));
        // A family no specification names.
        assert_eq!(
            parse_endpoints(4, 2, &[]),
            Err(V2Error::Invalid("v2 header has an unknown address family"))
        );
    }
}
