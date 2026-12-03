//! `SitePort` — the `port` of a site: one port, or on a `tcp` site a range of them.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The `port` of a site: one port (`8080`), or on a `tcp` site a range (`"5000-5010"`).
///
/// A range is read as it is written, an inverted one or one with port 0 included: `validate` reports those with the
/// site's path, so the error names the field instead of failing the whole parse. A range of one port (`"8080-8080"`)
/// is the single port and is written back as a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SitePort {
    first: u16,
    last: u16,
}

impl SitePort {
    /// The most ports one range may hold: each is a listening socket (a file descriptor) of its own, and a cap keeps
    /// `1-65535` from being a typo that opens every port.
    pub const MAX_RANGE: usize = 1024;

    pub const fn single(port: u16) -> Self {
        Self {
            first: port,
            last: port,
        }
    }

    pub const fn range(first: u16, last: u16) -> Self {
        Self { first, last }
    }

    /// The port of a single-port site, the first one of a range.
    pub const fn first(self) -> u16 {
        self.first
    }

    pub const fn last(self) -> u16 {
        self.last
    }

    pub const fn is_range(self) -> bool {
        self.first != self.last
    }

    /// `true` when the range runs backwards (`"5010-5000"`): it holds no port.
    pub const fn is_inverted(self) -> bool {
        self.first > self.last
    }

    /// How many ports it holds; 0 for an inverted range.
    pub fn count(self) -> usize {
        if self.is_inverted() {
            0
        } else {
            usize::from(self.last - self.first) + 1
        }
    }

    pub fn contains(self, port: u16) -> bool {
        (self.first..=self.last).contains(&port)
    }

    /// `true` when the two share a port.
    pub fn overlaps(self, other: Self) -> bool {
        !self.is_inverted()
            && !other.is_inverted()
            && self.first <= other.last
            && other.first <= self.last
    }

    pub fn ports(self) -> impl Iterator<Item = u16> {
        self.first..=self.last
    }
}

impl From<u16> for SitePort {
    fn from(port: u16) -> Self {
        Self::single(port)
    }
}

impl PartialEq<u16> for SitePort {
    fn eq(&self, other: &u16) -> bool {
        *self == Self::single(*other)
    }
}

impl fmt::Display for SitePort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_range() {
            write!(f, "{}-{}", self.first, self.last)
        } else {
            write!(f, "{}", self.first)
        }
    }
}

impl FromStr for SitePort {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // The rejected text is not echoed back: it reaches parse diagnostics, and a mistyped field can hold a
        // secret (`diagnostics_do_not_echo_the_rejected_value`). The field's path in the config names it.
        let err =
            || "a port is a number (0-65535), or a range of them like \"5000-5010\"".to_owned();
        let number = |t: &str| {
            // No trimming: the JSON schema (`conduit.schema.json`) accepts digit runs only, and the runtime
            // refuses what the schema refuses — `port: " 8080 "` is a mistake, not a port.
            if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
                return Err(err());
            }
            t.parse::<u16>().map_err(|_| err())
        };
        match s.split_once('-') {
            Some((first, last)) => Ok(Self::range(number(first)?, number(last)?)),
            None => number(s).map(Self::single),
        }
    }
}

impl Serialize for SitePort {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.is_range() {
            serializer.collect_str(self)
        } else {
            serializer.serialize_u16(self.first)
        }
    }
}

impl<'de> Deserialize<'de> for SitePort {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PortVisitor;

        impl Visitor<'_> for PortVisitor {
            type Value = SitePort;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a port number or a range like \"5000-5010\"")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<SitePort, E> {
                u16::try_from(v)
                    .map(SitePort::single)
                    .map_err(|_| E::invalid_value(de::Unexpected::Unsigned(v), &"a port (0-65535)"))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<SitePort, E> {
                u16::try_from(v)
                    .map(SitePort::single)
                    .map_err(|_| E::invalid_value(de::Unexpected::Signed(v), &"a port (0-65535)"))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<SitePort, E> {
                v.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(PortVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_and_a_range_parse_and_write_back() {
        let one: SitePort = serde_json::from_str("8080").unwrap();
        assert_eq!(one, 8080);
        assert!(!one.is_range());
        assert_eq!(serde_json::to_string(&one).unwrap(), "8080");

        let range: SitePort = serde_json::from_str(r#""5000-5010""#).unwrap();
        assert_eq!(
            (range.first(), range.last(), range.count()),
            (5000, 5010, 11)
        );
        assert_eq!(serde_json::to_string(&range).unwrap(), r#""5000-5010""#);
        assert_eq!(range.to_string(), "5000-5010");
    }

    #[test]
    fn a_numeric_string_is_the_single_port_and_a_one_port_range_is_written_as_a_number() {
        let from_text: SitePort = serde_json::from_str(r#""8080""#).unwrap();
        assert_eq!(from_text, 8080);
        let same: SitePort = serde_json::from_str(r#""8080-8080""#).unwrap();
        assert_eq!(serde_json::to_string(&same).unwrap(), "8080");
    }

    #[test]
    fn a_bad_port_names_what_was_expected() {
        for bad in [
            r#""abc""#,
            r#""5000-""#,
            r#""-5000""#,
            r#""5000-5010-5020""#,
            r#""70000-70001""#,
            "70000",
            "-1",
            r#""+8080""#,
            r#""5000-+5010""#,
            r#"" 8080""#,
            r#""8080 ""#,
            r#""5000 - 5010""#,
            "1.5",
            "true",
        ] {
            assert!(serde_json::from_str::<SitePort>(bad).is_err(), "{bad}");
        }
        let e = serde_json::from_str::<SitePort>(r#""x-y""#)
            .unwrap_err()
            .to_string();
        assert!(e.contains("5000-5010"), "{e}");
    }

    #[test]
    fn an_inverted_range_parses_and_holds_no_port() {
        let r: SitePort = serde_json::from_str(r#""5010-5000""#).unwrap();
        assert!(r.is_inverted());
        assert_eq!((r.count(), r.ports().count()), (0, 0));
        assert!(!r.overlaps(SitePort::single(5005)));
        assert!(!SitePort::single(5005).overlaps(r));
    }

    #[test]
    fn overlap_and_membership() {
        let a = SitePort::range(5000, 5010);
        assert!(a.contains(5000) && a.contains(5010) && !a.contains(5011));
        assert!(a.overlaps(SitePort::single(5010)));
        assert!(a.overlaps(SitePort::range(4990, 5000)));
        assert!(a.overlaps(SitePort::range(5005, 6000)));
        assert!(!a.overlaps(SitePort::range(5011, 6000)));
        assert!(!a.overlaps(SitePort::single(4999)));
    }
}
