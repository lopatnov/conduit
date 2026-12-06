use serde::{Deserialize, Serialize};

/// UDP datagram proxy configuration.
///
/// Relays datagrams between one client port and one of the specified upstream
/// addresses. A session is a client `IP:port` pinned to one upstream (a
/// connected socket); the pin is chosen on the session's first datagram and
/// kept for its whole life, so a multi-datagram exchange always reaches the
/// same upstream (a per-datagram pick would tear apart QUIC and WireGuard
/// handshakes — issue #757).
///
/// Delivery is **at-most-once**: a datagram that cannot be sent is retried on
/// the remaining targets once each and then dropped — there is no
/// retransmission, so a proxy can never duplicate a datagram the upstream
/// acts on twice.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UdpConfig {
    /// Upstream addresses to forward datagrams to, e.g. `["dns1:53"]`.
    /// Plain `host:port` strings — no `http://` prefix.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Load balancing strategy: `"round-robin"` (default) or `"random"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    /// Seconds a session may be quiet, in both directions, before it is
    /// dropped and its upstream socket closed (default: 20; `0` = never).
    /// UDP has no close: the quiet timeout is the only thing that retires a
    /// session an operator stopped using, so it is set low — a DNS or NTP
    /// exchange is over in seconds, and holding 20s of quiet sessions costs
    /// one file descriptor each (issue #757).
    #[serde(rename = "idleTimeoutSecs", skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// Most sessions open on this site at once; a datagram from a session
    /// over it is dropped at once, before an upstream is chosen (default: no
    /// limit). Each session holds one upstream socket, so this is also the
    /// cap on the file descriptors a site spends on UDP.
    #[serde(rename = "maxConnections", skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<u32>,
    /// Most sessions open at once from one client address (default: no
    /// limit). IPv6 clients are counted per /64, an IPv4-mapped IPv6 address
    /// as the IPv4 address it carries.
    #[serde(
        rename = "maxConnectionsPerIp",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_connections_per_ip: Option<u32>,
    /// Upstream datagrams expected per client datagram: the session ends
    /// once that many have been relayed back (nginx `proxy_responses`).
    /// Default: `0` — never end a session early, relay everything until
    /// `idleTimeoutSecs`. That is one lower than nginx's default of `1`,
    /// on purpose: an upstream that speaks first (a WireGuard keepalive, a
    /// second DNS answer) would be dropped by an early end, and a UDP proxy
    /// that is safe for bidirectional protocols must not assume one answer
    /// per packet. Set `1` (or more) for strict request/response protocols
    /// to retire the upstream socket as soon as the answer arrived.
    #[serde(rename = "responsesPerPacket", skip_serializing_if = "Option::is_none")]
    pub responses_per_packet: Option<u32>,
    /// Datagrams per client address per window (issue #757). Without it one
    /// client can spend the whole site's `maxConnections` on junk sessions.
    #[serde(rename = "rateLimitPerIp", skip_serializing_if = "Option::is_none")]
    pub rate_limit_per_ip: Option<PerIpRateLimit>,
    /// Terminate DTLS on this site's port: clients handshake with the
    /// site's certificate and the decrypted datagrams are proxied to
    /// `targets` in the clear (issue #757). Requires the `dtls` feature —
    /// without it the site is refused at start-up with a recompile hint,
    /// rustls has no DTLS so this rides on OpenSSL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dtls: Option<DtlsConfig>,
}

impl UdpConfig {
    /// The idle timeout of a session when `idleTimeoutSecs` is not set
    /// (issue #757: 20s — a DNS or NTP exchange is over in seconds).
    pub const DEFAULT_IDLE_SECS: u64 = 20;

    /// The idle timeout as a duration; `None` when set to `0` (never).
    pub fn idle_timeout(&self) -> Option<std::time::Duration> {
        match self.idle_timeout_secs.unwrap_or(Self::DEFAULT_IDLE_SECS) {
            0 => None,
            secs => Some(std::time::Duration::from_secs(secs)),
        }
    }
}

/// `sites[].udp.rateLimitPerIp`: datagrams one client address may send per
/// window. Same token-bucket shape and names as the HTTP `rateLimit` block.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PerIpRateLimit {
    /// Datagrams one client address may send per `windowSecs`, sustained.
    pub limit: u64,
    /// Window length in seconds (default: 1).
    #[serde(rename = "windowSecs", skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<u64>,
    /// Burst capacity on top of `limit`: the bucket starts with
    /// `limit + burst` tokens and refills at `limit / windowSecs` per
    /// second, so a short spike of `limit + burst` datagrams passes while
    /// the sustained rate stays capped (default: no burst).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub burst: Option<u64>,
}

impl PerIpRateLimit {
    /// The window length as a duration (default: 1s).
    pub fn window(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.window_secs.unwrap_or(1).max(1))
    }

    /// The bucket's full capacity: `limit + burst`.
    pub fn capacity(&self) -> u64 {
        self.limit.saturating_add(self.burst.unwrap_or(0))
    }

    /// Tokens added per second.
    pub fn refill_per_sec(&self) -> f64 {
        self.limit as f64 / self.window().as_secs_f64()
    }
}

/// `sites[].udp.dtls`: the certificate a DTLS client is handed.
///
/// Same shape as the site-level `tls` block's `cert`/`key` (PEM paths). A
/// `dtls` block without both is refused at validation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DtlsConfig {
    /// Path to the certificate chain (PEM).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cert: Option<String>,
    /// Path to the private key (PEM).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_timeout_defaults_to_twenty_seconds() {
        let cfg = UdpConfig {
            targets: vec!["dns:53".to_owned()],
            ..UdpConfig::default()
        };
        assert_eq!(UdpConfig::DEFAULT_IDLE_SECS, 20);
        assert_eq!(cfg.idle_timeout(), Some(std::time::Duration::from_secs(20)));
    }

    #[test]
    fn idle_timeout_zero_is_never() {
        let cfg = UdpConfig {
            idle_timeout_secs: Some(0),
            ..UdpConfig::default()
        };
        assert_eq!(cfg.idle_timeout(), None);
    }

    #[test]
    fn idle_timeout_written_out_is_respected() {
        let cfg = UdpConfig {
            idle_timeout_secs: Some(60),
            ..UdpConfig::default()
        };
        assert_eq!(cfg.idle_timeout(), Some(std::time::Duration::from_secs(60)));
    }

    #[test]
    fn rate_limit_defaults_and_capacity() {
        let cfg = PerIpRateLimit {
            limit: 100,
            burst: Some(20),
            ..PerIpRateLimit::default()
        };
        assert_eq!(cfg.window(), std::time::Duration::from_secs(1));
        assert_eq!(cfg.capacity(), 120);
        assert!((cfg.refill_per_sec() - 100.0).abs() < 1e-9);
    }

    #[test]
    fn rate_limit_window_written_out() {
        let cfg = PerIpRateLimit {
            limit: 600,
            window_secs: Some(60),
            ..PerIpRateLimit::default()
        };
        assert_eq!(cfg.window(), std::time::Duration::from_secs(60));
        assert!((cfg.refill_per_sec() - 10.0).abs() < 1e-9);
    }

    #[test]
    fn unknown_fields_are_refused_not_silently_dropped() {
        // A misspelled knob must not parse into a config that silently
        // ignores it (#510).
        let json = r#"{"targets":["a:1"],"idleTimeout":5}"#;
        let parsed: Result<UdpConfig, _> = serde_json::from_str(json);
        assert!(parsed.is_err(), "unknown key idleTimeout must be refused");
    }
}
