//! Config validation for `udp`: called by the root crate's `config::validate`.

use conduit_config_core::validation::ValidationError;

use crate::config::{PerIpRateLimit, UdpConfig};
use crate::target::Target;

/// Validate the `targets` and knobs of a UDP proxy site (`udp: { targets: [..] }`). `port_is_range`
/// says the site listens on a port range, the only place a target may be a bare host (see [`Target`]).
///
/// The combination checks that need the whole site (`udp` next to `proxy` or `static`) stay in the
/// root crate's `config::validate`, which calls this first, so the order of the reported errors is unchanged.
pub fn validate_udp(
    udp: &UdpConfig,
    port_is_range: bool,
    prefix: &str,
    errors: &mut Vec<ValidationError>,
) {
    if udp.targets.is_empty() {
        errors.push(ValidationError::new(
            format!("{prefix}.udp.targets"),
            "at least one target is required for a UDP proxy site",
        ));
    }
    // A cap of 0 would drop every datagram: that is a mistake, not "no limit" (omit the field for that).
    for (field, value) in [
        ("maxConnections", udp.max_connections),
        ("maxConnectionsPerIp", udp.max_connections_per_ip),
    ] {
        if value == Some(0) {
            errors.push(ValidationError::new(
                format!("{prefix}.udp.{field}"),
                format!("{field} must be at least 1 (omit it for no limit)"),
            ));
        }
    }
    if let (Some(site), Some(per_ip)) = (udp.max_connections, udp.max_connections_per_ip) {
        if per_ip > site {
            errors.push(ValidationError::warning(
                format!("{prefix}.udp.maxConnectionsPerIp"),
                format!(
                    "maxConnectionsPerIp ({per_ip}) is above maxConnections ({site}), so one client can use the whole \
                     site and the per-client limit never applies"
                ),
            ));
        }
    }
    if let Some(strategy) = udp.strategy.as_deref() {
        if !strategy.eq_ignore_ascii_case("round-robin") && !strategy.eq_ignore_ascii_case("random")
        {
            errors.push(ValidationError::new(
                format!("{prefix}.udp.strategy"),
                format!(
                    "invalid strategy \"{strategy}\" — only \"round-robin\" and \"random\" are supported"
                ),
            ));
        }
    }
    for (i, t) in udp.targets.iter().enumerate() {
        let at = format!("{prefix}.udp.targets[{i}]");
        // Targets are "host:port" (or, on a port-range site, a bare host) — no URL scheme.
        if ["http://", "https://", "ws://", "wss://"]
            .iter()
            .any(|scheme| t.starts_with(scheme))
        {
            errors.push(ValidationError::new(
                at,
                format!("UDP target \"{t}\" must be a plain host:port — no http:// prefix"),
            ));
            continue;
        }
        match Target::parse(t) {
            Some(target) if target.is_bare_host() && !port_is_range => {
                errors.push(ValidationError::new(
                    at,
                    format!(
                        "UDP target \"{t}\" must include a port, e.g. \"host:53\". A host without a port is only for a \
                         site with a port range (port: \"5000-5010\"), where it is reached on the port the client sent to"
                    ),
                ));
            }
            Some(_) => {}
            None => errors.push(ValidationError::new(
                at,
                if port_is_range {
                    format!(
                        "UDP target \"{t}\" must be \"host:53\" (or \"[::1]:53\" for IPv6), or a host alone \
                         (\"host\", \"[::1]\") to use the port the client sent to"
                    )
                } else {
                    format!(
                        "UDP target \"{t}\" must include a port, e.g. \"host:53\" \
                         or \"[::1]:53\" for IPv6"
                    )
                },
            )),
        }
    }
    if let Some(rate_limit) = &udp.rate_limit_per_ip {
        validate_rate_limit_per_ip(rate_limit, prefix, errors);
    }
    if let Some(dtls) = &udp.dtls {
        validate_dtls(dtls, prefix, errors);
    }
}

/// Validate `udp.rateLimitPerIp` (the token-bucket shape of the HTTP `rateLimit` block).
fn validate_rate_limit_per_ip(
    cfg: &PerIpRateLimit,
    prefix: &str,
    errors: &mut Vec<ValidationError>,
) {
    let path = format!("{prefix}.udp.rateLimitPerIp");
    if cfg.limit == 0 {
        errors.push(ValidationError::new(
            format!("{path}.limit"),
            "limit must be greater than 0",
        ));
    }
    if cfg.window_secs == Some(0) {
        errors.push(ValidationError::new(
            format!("{path}.windowSecs"),
            "windowSecs must be greater than 0 (omit it for the default of 1)",
        ));
    }
}

/// Validate `udp.dtls`: the certificate and the key are required together.
fn validate_dtls(cfg: &crate::config::DtlsConfig, prefix: &str, errors: &mut Vec<ValidationError>) {
    let path = format!("{prefix}.udp.dtls");
    if cfg.cert.is_none() {
        errors.push(ValidationError::new(
            format!("{path}.cert"),
            "dtls.cert is required: the path of the PEM certificate chain DTLS clients are handed",
        ));
    }
    if cfg.key.is_none() {
        errors.push(ValidationError::new(
            format!("{path}.key"),
            "dtls.key is required: the path of the PEM private key that matches dtls.cert",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errors_for(targets: &[&str]) -> Vec<ValidationError> {
        let udp = UdpConfig {
            targets: targets.iter().map(|t| (*t).to_owned()).collect(),
            ..UdpConfig::default()
        };
        let mut errors = Vec::new();
        validate_udp(&udp, false, "sites[0]", &mut errors);
        errors
    }

    fn limit_findings(site: Option<u32>, per_ip: Option<u32>) -> Vec<ValidationError> {
        let udp = UdpConfig {
            targets: vec!["dns:53".to_owned()],
            max_connections: site,
            max_connections_per_ip: per_ip,
            ..UdpConfig::default()
        };
        let mut errors = Vec::new();
        validate_udp(&udp, false, "sites[0]", &mut errors);
        errors
    }

    #[test]
    fn a_zero_cap_is_a_hard_error_and_a_positive_one_is_clean() {
        use conduit_config_core::validation::Severity;
        for (site, per_ip, path) in [
            (Some(0), None, "sites[0].udp.maxConnections"),
            (None, Some(0), "sites[0].udp.maxConnectionsPerIp"),
        ] {
            let e = limit_findings(site, per_ip);
            assert_eq!(e.len(), 1, "{e:?}");
            assert_eq!(e[0].path, path);
            assert_eq!(e[0].severity, Severity::Error);
        }
        assert!(limit_findings(Some(100), Some(10)).is_empty());
        assert!(limit_findings(None, None).is_empty());
        assert!(limit_findings(Some(10), Some(10)).is_empty());
    }

    #[test]
    fn a_per_client_cap_above_the_site_cap_is_a_warning() {
        use conduit_config_core::validation::Severity;
        let e = limit_findings(Some(10), Some(20));
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].severity, Severity::Warning);
        assert!(e[0].message.contains("never applies"), "{e:?}");
    }

    #[test]
    fn a_url_scheme_on_a_udp_target_is_refused() {
        for target in [
            "http://dns:53",
            "https://dns:53",
            "ws://dns:53",
            "wss://dns:53",
        ] {
            let errors = errors_for(&[target]);
            assert_eq!(errors.len(), 1, "{target}");
            assert!(errors[0].message.contains("plain host:port"), "{target}");
        }
        assert!(errors_for(&["dns:53"]).is_empty());
    }

    fn range_errors_for(targets: &[&str]) -> Vec<ValidationError> {
        let udp = UdpConfig {
            targets: targets.iter().map(|t| (*t).to_owned()).collect(),
            ..Default::default()
        };
        let mut errors = Vec::new();
        validate_udp(&udp, true, "sites[0]", &mut errors);
        errors
    }

    #[test]
    fn a_bare_host_is_only_for_a_port_range_site() {
        for t in ["dns", "10.0.0.5", "[::1]", "::1"] {
            let single = errors_for(&[t]);
            assert_eq!(single.len(), 1, "{t}: a single-port site needs the port");
            assert!(
                single[0]
                    .message
                    .contains("only for a site with a port range"),
                "{t}"
            );
            assert!(
                range_errors_for(&[t]).is_empty(),
                "{t}: on a range it takes the client's port"
            );
        }
    }

    #[test]
    fn a_target_with_its_own_port_is_fine_on_both_and_junk_is_not() {
        assert!(errors_for(&["dns:53", "[::1]:53"]).is_empty());
        assert!(range_errors_for(&["dns:53", "[::1]:53", "dns"]).is_empty());
        for t in ["53", "dns:", "dns:99999", "a:b:80", "http://dns"] {
            assert_eq!(errors_for(&[t]).len(), 1, "{t}");
            assert_eq!(range_errors_for(&[t]).len(), 1, "{t}");
        }
    }

    fn strategy_findings(strategy: Option<&str>) -> Vec<ValidationError> {
        let udp = UdpConfig {
            targets: vec!["dns:53".to_owned()],
            strategy: strategy.map(str::to_owned),
            ..UdpConfig::default()
        };
        let mut errors = Vec::new();
        validate_udp(&udp, false, "sites[0]", &mut errors);
        errors
    }

    #[test]
    fn an_unknown_strategy_is_caught_at_load_time_not_silently_round_robin() {
        use conduit_config_core::validation::Severity;
        for s in ["round_robin", "least-conn", "Round Robin", ""] {
            let e = strategy_findings(Some(s));
            assert_eq!(e.len(), 1, "{s}: {e:?}");
            assert_eq!(e[0].path, "sites[0].udp.strategy");
            assert_eq!(e[0].severity, Severity::Error);
        }
        assert!(strategy_findings(None).is_empty());
        assert!(strategy_findings(Some("round-robin")).is_empty());
        assert!(strategy_findings(Some("RANDOM")).is_empty());
    }

    fn rate_limit_findings(cfg: PerIpRateLimit) -> Vec<ValidationError> {
        let udp = UdpConfig {
            targets: vec!["dns:53".to_owned()],
            rate_limit_per_ip: Some(cfg),
            ..UdpConfig::default()
        };
        let mut errors = Vec::new();
        validate_udp(&udp, false, "sites[0]", &mut errors);
        errors
    }

    #[test]
    fn rate_limit_bounds() {
        use conduit_config_core::validation::Severity;
        assert!(rate_limit_findings(PerIpRateLimit {
            limit: 100,
            window_secs: None,
            burst: Some(20)
        })
        .is_empty());
        let e = rate_limit_findings(PerIpRateLimit {
            limit: 0,
            window_secs: None,
            burst: None,
        });
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].path, "sites[0].udp.rateLimitPerIp.limit");
        assert_eq!(e[0].severity, Severity::Error);
        let e = rate_limit_findings(PerIpRateLimit {
            limit: 10,
            window_secs: Some(0),
            burst: None,
        });
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].path, "sites[0].udp.rateLimitPerIp.windowSecs");
    }

    fn dtls_findings(cert: Option<&str>, key: Option<&str>) -> Vec<ValidationError> {
        let udp = UdpConfig {
            targets: vec!["dns:53".to_owned()],
            dtls: Some(crate::config::DtlsConfig {
                cert: cert.map(str::to_owned),
                key: key.map(str::to_owned),
            }),
            ..UdpConfig::default()
        };
        let mut errors = Vec::new();
        validate_udp(&udp, false, "sites[0]", &mut errors);
        errors
    }

    #[test]
    fn dtls_needs_cert_and_key_together() {
        assert!(dtls_findings(Some("cert.pem"), Some("key.pem")).is_empty());
        let e = dtls_findings(None, Some("key.pem"));
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].path, "sites[0].udp.dtls.cert");
        let e = dtls_findings(Some("cert.pem"), None);
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].path, "sites[0].udp.dtls.key");
        let e = dtls_findings(None, None);
        assert_eq!(e.len(), 2, "{e:?}");
    }
}
