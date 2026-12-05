//! CIDR and exact-address matching, shared by every feature that takes a list of IP addresses and networks
//! (`ipFilter`, the PROXY protocol's `trustedSources`).
//!
//! A rule is an address (`"203.0.113.5"`, `"2001:db8::1"`) or a network (`"10.0.0.0/8"`, `"2001:db8::/32"`). An IPv4-mapped
//! IPv6 address (`::ffff:a.b.c.d`) is the IPv4 address it carries, on both sides of the comparison.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Prefix length at which the IPv4 space starts inside an IPv4-mapped IPv6 network (`::ffff:a.b.c.d/96` is every IPv4 address).
const MAPPED_PREFIX: u32 = 96;

/// `true` when `rule` is a valid address or a valid CIDR block (prefix at most 32 for IPv4, 128 for IPv6; an IPv4-mapped
/// IPv6 network needs at least 96).
pub fn is_valid_ip_or_cidr(s: &str) -> bool {
    if let Some((addr, prefix)) = s.split_once('/') {
        let Ok(ip) = addr.parse::<IpAddr>() else {
            return false;
        };
        let Ok(prefix_len) = prefix.parse::<u32>() else {
            return false;
        };
        let max_prefix = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        // An IPv4-mapped network counts bits of the 128-bit address, so below 96 it would name more than the IPv4 space
        // (`::ffff:10.0.0.0/8` is `::/8`, every IPv4 address). Refuse it rather than let an IPv4-style prefix widen a rule.
        if let IpAddr::V6(v6) = ip {
            if v6.to_ipv4_mapped().is_some() && prefix_len < MAPPED_PREFIX {
                return false;
            }
        }
        prefix_len <= max_prefix
    } else {
        s.parse::<IpAddr>().is_ok()
    }
}

/// One address-or-network rule, parsed once and matched many times: the form a hot path should hold
/// (`ipFilter` rules and the PROXY protocol's `trustedSources` are matched per request or per datagram,
/// not per configuration load). [`Rule::parse`] accepts exactly the strings [`matches_rule`] accepts and
/// [`Rule::matches`] answers exactly what [`matches_rule`] answers — the string form is a thin wrapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// The address an exact rule names, or the network address of a CIDR rule.
    addr: IpAddr,
    /// The prefix of a CIDR rule; `None` for an exact address.
    prefix: Option<u32>,
}

impl Rule {
    /// Parse one rule: an address (`"203.0.113.5"`) or a network (`"10.0.0.0/8"`). `None` for a string
    /// [`matches_rule`] would match nothing by (an unparsable address or prefix).
    pub fn parse(rule: &str) -> Option<Self> {
        if let Some((addr_s, prefix_s)) = rule.split_once('/') {
            let prefix = prefix_s.parse::<u32>().ok()?;
            let addr = addr_s.parse::<IpAddr>().ok()?;
            return Some(Self {
                addr,
                prefix: Some(prefix),
            });
        }
        Some(Self {
            addr: rule.parse::<IpAddr>().ok()?,
            prefix: None,
        })
    }

    /// `true` when `ip` is the address the rule names or lies inside the network it names.
    pub fn matches(&self, ip: &IpAddr) -> bool {
        match self.prefix {
            Some(prefix) => in_subnet(ip, &self.addr, prefix),
            None => self.addr.to_canonical() == ip.to_canonical(),
        }
    }
}

/// `true` when `ip` is the address `rule` names or lies inside the network it names. An invalid rule matches nothing.
pub fn matches_rule(ip: &IpAddr, rule: &str) -> bool {
    Rule::parse(rule).is_some_and(|r| r.matches(ip))
}

fn in_subnet(ip: &IpAddr, net: &IpAddr, prefix: u32) -> bool {
    match (ip, net) {
        (IpAddr::V4(ip4), IpAddr::V4(net4)) => ipv4_in_subnet(*ip4, *net4, prefix),
        (IpAddr::V6(ip6), IpAddr::V6(net6)) => {
            // A mapped network shorter than /96 is refused by validation; matching it must not widen either.
            if net6.to_ipv4_mapped().is_some() && prefix < MAPPED_PREFIX {
                return false;
            }
            ipv6_in_subnet(*ip6, *net6, prefix)
        }
        // Handle IPv4-mapped IPv6 addresses (e.g. ::ffff:127.0.0.1 vs 127.0.0.1)
        (IpAddr::V6(ip6), IpAddr::V4(net4)) => {
            if let Some(ip4) = ip6.to_ipv4_mapped() {
                ipv4_in_subnet(ip4, *net4, prefix)
            } else {
                false
            }
        }
        // The prefix of an IPv4-mapped network counts bits of the 128-bit address (`::ffff:192.0.2.0/120` is the IPv4
        // `192.0.2.0/24`), so compare in IPv6 form rather than reusing the prefix as an IPv4 one.
        (IpAddr::V4(ip4), IpAddr::V6(net6)) => {
            if net6.to_ipv4_mapped().is_some() && prefix >= MAPPED_PREFIX {
                ipv6_in_subnet(ip4.to_ipv6_mapped(), *net6, prefix)
            } else {
                false
            }
        }
    }
}

fn ipv4_in_subnet(ip: Ipv4Addr, net: Ipv4Addr, prefix: u32) -> bool {
    if prefix == 0 {
        return true;
    }
    if prefix > 32 {
        return false;
    }
    let mask = u32::MAX << (32 - prefix);
    (u32::from(ip) & mask) == (u32::from(net) & mask)
}

fn ipv6_in_subnet(ip: Ipv6Addr, net: Ipv6Addr, prefix: u32) -> bool {
    if prefix == 0 {
        return true;
    }
    if prefix > 128 {
        return false;
    }
    let mask = u128::MAX << (128 - prefix);
    (u128::from(ip) & mask) == (u128::from(net) & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_ipv4_match() {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(matches_rule(&ip, "127.0.0.1"));
        assert!(!matches_rule(&ip, "127.0.0.2"));
    }

    #[test]
    fn cidr_ipv4() {
        let ip: IpAddr = "192.168.1.100".parse().unwrap();
        assert!(matches_rule(&ip, "192.168.1.0/24"));
        assert!(matches_rule(&ip, "192.168.0.0/16"));
        assert!(matches_rule(&ip, "192.0.0.0/8"));
        assert!(matches_rule(&ip, "0.0.0.0/0"));
        assert!(!matches_rule(&ip, "10.0.0.0/8"));
    }

    #[test]
    fn cidr_ipv4_prefix32_exact() {
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        assert!(matches_rule(&ip, "10.0.0.1/32"));
        assert!(!matches_rule(&ip, "10.0.0.2/32"));
    }

    #[test]
    fn cidr_ipv4_prefix0_matches_all() {
        let ip: IpAddr = "1.2.3.4".parse().unwrap();
        assert!(matches_rule(&ip, "0.0.0.0/0"));
    }

    #[test]
    fn exact_ipv6_match() {
        let ip: IpAddr = "::1".parse().unwrap();
        assert!(matches_rule(&ip, "::1"));
        assert!(!matches_rule(&ip, "::2"));
    }

    #[test]
    fn cidr_ipv6() {
        let ip: IpAddr = "2001:db8::1".parse().unwrap();
        assert!(matches_rule(&ip, "2001:db8::/32"));
        assert!(!matches_rule(&ip, "2001:db9::/32"));
    }

    #[test]
    fn ipv4_mapped_ipv6_matches_plain_ipv4_rule() {
        // ::ffff:203.0.113.5 is the IPv4-mapped IPv6 form of 203.0.113.5.
        // A plain (non-CIDR) rule of "203.0.113.5" must still match it —
        // the equivalent CIDR rule "203.0.113.5/32" already does via
        // in_subnet's normalization; the exact-match branch must too.
        let ip: IpAddr = "::ffff:203.0.113.5".parse().unwrap();
        assert!(matches_rule(&ip, "203.0.113.5"));
        assert!(!matches_rule(&ip, "203.0.113.6"));
    }

    #[test]
    fn ipv4_mapped_ipv6_matches_ipv4_subnet() {
        // ::ffff:127.0.0.1 is the IPv4-mapped IPv6 form of 127.0.0.1.
        // It should match an IPv4 CIDR rule.
        let ip: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(matches_rule(&ip, "127.0.0.0/8"));
        assert!(!matches_rule(&ip, "10.0.0.0/8"));
    }

    #[test]
    fn a_mapped_network_matches_the_ipv4_peer_it_names() {
        // The prefix of a mapped network is over 128 bits: /128 is one host, /120 the IPv4 /24, /96 every IPv4 address.
        let ip: IpAddr = "192.0.2.7".parse().unwrap();
        let mapped_ip: IpAddr = "::ffff:192.0.2.7".parse().unwrap();
        for rule in [
            "::ffff:192.0.2.7/128",
            "::ffff:192.0.2.0/120",
            "::ffff:192.0.0.0/112",
            "::ffff:0.0.0.0/96",
        ] {
            assert!(matches_rule(&ip, rule), "{rule} against the IPv4 form");
            assert!(
                matches_rule(&mapped_ip, rule),
                "{rule} against the mapped form"
            );
        }
        for rule in [
            "::ffff:192.0.2.8/128",
            "::ffff:192.0.3.0/120",
            "::ffff:10.0.0.0/104",
        ] {
            assert!(!matches_rule(&ip, rule), "{rule} must not match");
            assert!(!matches_rule(&mapped_ip, rule), "{rule} must not match");
        }
    }

    #[test]
    fn a_mapped_network_shorter_than_96_is_refused_and_matches_nothing() {
        // `::ffff:10.0.0.0/8` read with an IPv4-style prefix used to mean 10.0.0.0/8; as an IPv6 network it is `::/8`.
        for rule in [
            "::ffff:10.0.0.0/8",
            "::ffff:192.0.2.0/24",
            "::ffff:0.0.0.0/0",
            "::ffff:10.0.0.0/95",
        ] {
            assert!(!is_valid_ip_or_cidr(rule), "{rule} must be refused");
            for peer in ["10.1.2.3", "192.0.2.7", "::ffff:10.1.2.3"] {
                let ip: IpAddr = peer.parse().unwrap();
                assert!(!matches_rule(&ip, rule), "{rule} must not match {peer}");
            }
        }
        assert!(is_valid_ip_or_cidr("::ffff:10.0.0.0/96"));
        assert!(is_valid_ip_or_cidr("::ffff:10.0.0.0/104"));
        // A plain IPv6 network with a short prefix is untouched.
        assert!(is_valid_ip_or_cidr("2001:db8::/32"));
        assert!(is_valid_ip_or_cidr("::/0"));
    }

    #[test]
    fn ipv6_not_mapped_does_not_match_ipv4_subnet() {
        // A regular IPv6 address (not IPv4-mapped) must NOT match an IPv4 rule.
        let ip: IpAddr = "2001:db8::1".parse().unwrap();
        assert!(!matches_rule(&ip, "127.0.0.0/8"));
    }

    #[test]
    fn ipv4_does_not_match_ipv6_subnet() {
        // An IPv4 address must not match a non-IPv4-mapped IPv6 network.
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(!matches_rule(&ip, "2001:db8::/32"));
    }

    #[test]
    fn invalid_cidr_address_returns_false() {
        let ip: IpAddr = "1.2.3.4".parse().unwrap();
        // "not-an-ip/24" — address part fails to parse → false
        assert!(!matches_rule(&ip, "not-an-ip/24"));
        // "1.2.3.4/abc" — prefix part fails to parse → false
        assert!(!matches_rule(&ip, "1.2.3.4/abc"));
    }

    #[test]
    fn the_parsed_rule_answers_what_the_string_form_answers() {
        let ip: IpAddr = "192.168.1.100".parse().unwrap();
        let rule = Rule::parse("192.168.1.0/24").unwrap();
        assert!(rule.matches(&ip));
        assert!(matches_rule(&ip, "192.168.1.0/24"));
        // An exact rule matches by canonical address, an invalid one parses to nothing at all.
        assert!(Rule::parse("192.168.1.100").unwrap().matches(&ip));
        assert!(!rule.matches(&"192.168.2.100".parse().unwrap()));
        assert!(Rule::parse("not-an-ip/24").is_none());
        assert!(Rule::parse("192.168.1.0/abc").is_none());
        assert!(Rule::parse("").is_none());
    }

    #[test]
    fn a_parsed_mapped_network_matches_the_way_the_string_form_does() {
        // /120 is the IPv4 /24 inside the mapped network; both forms must agree on both spellings of the peer.
        let rule = Rule::parse("::ffff:192.0.2.0/120").unwrap();
        for peer in ["192.0.2.7", "::ffff:192.0.2.7"] {
            let ip: IpAddr = peer.parse().unwrap();
            assert!(rule.matches(&ip), "{peer}");
            assert!(matches_rule(&ip, "::ffff:192.0.2.0/120"), "{peer}");
        }
        // 192.0.3.8 is a different /24, so it is outside ::ffff:192.0.2.0/120.
        let ip: IpAddr = "192.0.3.8".parse().unwrap();
        assert!(!rule.matches(&ip));
        // A mapped network shorter than /96 matches nothing, as the string form refuses to widen it.
        let short = Rule::parse("::ffff:10.0.0.0/8").unwrap();
        assert!(!short.matches(&"10.1.2.3".parse().unwrap()));
    }

    #[test]
    fn ipv4_prefix_zero_matches_all() {
        let ip: IpAddr = "203.0.113.5".parse().unwrap();
        assert!(ipv4_in_subnet(
            "203.0.113.5".parse().unwrap(),
            "0.0.0.0".parse().unwrap(),
            0
        ));
        let _ = ip; // silence unused warning
    }

    #[test]
    fn ipv6_prefix_zero_matches_all() {
        assert!(ipv6_in_subnet(
            "2001:db8::1".parse().unwrap(),
            "::".parse().unwrap(),
            0
        ));
    }

    #[test]
    fn ipv4_prefix_above_32_returns_false() {
        assert!(!ipv4_in_subnet(
            "1.2.3.4".parse().unwrap(),
            "1.2.3.4".parse().unwrap(),
            33
        ));
    }

    #[test]
    fn ipv6_prefix_above_128_returns_false() {
        assert!(!ipv6_in_subnet(
            "::1".parse().unwrap(),
            "::1".parse().unwrap(),
            129
        ));
    }
}
