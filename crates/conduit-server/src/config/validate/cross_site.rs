//! Checks that span more than one site: port conflicts, duplicate `host:port`, the HTTP-redirect
//! port collision and the multiple-Redis-URLs warning.

use std::collections::{BTreeMap, HashMap};

use super::ValidationError;

#[cfg(feature = "redis")]
use super::warnings::sanitize_for_log;
#[cfg(feature = "redis")]
use conduit_config_core::redact::redact_url;
#[cfg(feature = "redis")]
use conduit_config_core::scheme::is_redis_url;

use conduit_auth_forward::validate::AdminEndpoint;

use crate::config::defaults::DEFAULT_ADMIN_BIND;
use crate::config::schema::{AppConfig, ProxyProtocolConfig, SiteConfig, SitePort};

/// Warn (advisory, not fatal) when more than one distinct `redis://`/`rediss://`
/// URL is configured across every site/route/consumer `rateLimit.store` in the
/// whole config (issue #357).
///
/// Only one Redis connection is ever established per process
/// (`connect_redis_rate_limiter_if_configured` in `src/server/builder.rs`
/// connects to the first URL found scanning site → route → consumer, across
/// sites in order) — every level that names a *different* URL silently shares
/// that one connection instead of getting its own. This can't be a hard error
/// (a config with mismatched-but-harmless URLs, e.g. a typo'd port an operator
/// hasn't noticed yet, must still start), so it's `Severity::Warning` like the
/// near-expiry-cert check (#191/#253) — logged, not fatal.
#[cfg(feature = "redis")]
pub(super) fn check_redis_store_consistency(config: &AppConfig, errors: &mut Vec<ValidationError>) {
    let mut seen: Vec<String> = Vec::new();
    for site in &config.sites {
        collect_redis_stores(site, &mut seen);
    }

    let mut distinct: Vec<&str> = Vec::new();
    for url in &seen {
        if !distinct.contains(&url.as_str()) {
            distinct.push(url);
        }
    }

    if distinct.len() > 1 {
        // `validate_rate_limit` only checks the `redis://`/`rediss://` prefix
        // on `store` — it doesn't reject embedded control characters, so an
        // operator-supplied URL could carry a raw newline this far.
        // `sanitize_for_log` (in `warnings.rs`, also used for other config-derived
        // values reaching a warning/error message) escapes those before they
        // can forge a fake log line in this warning's output.
        let redacted: Vec<String> = distinct
            .iter()
            .map(|url| sanitize_for_log(&redact_url(url)))
            .collect();
        errors.push(ValidationError::warning(
            "rateLimit.store",
            format!(
                "multiple distinct Redis URLs configured across site/route/consumer \
                 rateLimit.store fields ({}). Only one Redis connection is ever \
                 established per process — Conduit will connect to '{}' and every \
                 other level configuring a different URL will silently share that \
                 same connection instead of getting its own. Point every level at \
                 the same Redis instance to avoid surprises.",
                redacted.join(", "),
                redacted[0]
            ),
        ));
    }
}

/// Collect every `redis://`/`rediss://` `rate_limit.store` value configured on
/// `site` — site-level, then per-route (`proxy` map AND `routes[]`, issue
/// #360), then per-consumer — in the same scan order as
/// `src/server/builder.rs::find_redis_rate_limit_store`, appending to `out`
/// (not deduped; the caller dedupes across all sites). Delegates to the
/// shared [`crate::config::rate_limit_scan::iter_rate_limit_configs`] walk.
#[cfg(feature = "redis")]
fn collect_redis_stores(site: &SiteConfig, out: &mut Vec<String>) {
    out.extend(
        crate::config::rate_limit_scan::iter_rate_limit_configs(site)
            .filter_map(|rl| rl.store.as_deref())
            .filter(|s| is_redis_url(s))
            .map(str::to_owned),
    );
}

pub(super) fn effective_port(site: &SiteConfig) -> u16 {
    site.port_or(if site.tls.is_some() { 443 } else { 80 })
}

/// The ports a `tcp` site claims on the OS: its whole range, or its one port (80 when it names none).
pub(super) fn tcp_claim(site: &SiteConfig) -> SitePort {
    site.port.unwrap_or_else(|| SitePort::single(80))
}

/// The ports every `tcp` site claims, in site order.
fn tcp_claims(config: &AppConfig) -> Vec<(SitePort, usize)> {
    config
        .sites
        .iter()
        .enumerate()
        .filter(|(_, s)| s.tcp.is_some())
        .map(|(i, s)| (tcp_claim(s), i))
        .collect()
}

/// The ports a `udp` site claims — its whole range, or its one port (80 when it names none), as the
/// builder binds it.
pub(super) fn udp_claim(site: &SiteConfig) -> SitePort {
    site.port.unwrap_or_else(|| SitePort::single(80))
}

fn check_tcp_site_port_conflicts(
    i: usize,
    claim: SitePort,
    claims: &[(SitePort, usize)],
    seen: &BTreeMap<(String, u16), usize>,
    errors: &mut Vec<ValidationError>,
) {
    for (prev, j) in claims {
        if prev.overlaps(claim) {
            let detail = if prev.is_range() || claim.is_range() {
                format!(" (port {prev})")
            } else {
                String::new()
            };
            errors.push(ValidationError::new(
                format!("sites[{i}].port"),
                format!("Port {claim} is already used by a TCP proxy site at sites[{j}]{detail}"),
            ));
        }
    }
    for (host, port) in seen.keys() {
        if claim.contains(*port) {
            errors.push(ValidationError::new(
                format!("sites[{i}].port"),
                format!("TCP proxy port {claim} conflicts with HTTP site '{host}:{port}'"),
            ));
        }
    }
}

fn check_http_site_port_conflicts(
    i: usize,
    site: &SiteConfig,
    port: u16,
    claims: &[(SitePort, usize)],
    seen: &mut BTreeMap<(String, u16), usize>,
    errors: &mut Vec<ValidationError>,
) {
    for (claim, j) in claims {
        if claim.contains(port) {
            let detail = if claim.is_range() {
                format!(" (port {claim})")
            } else {
                String::new()
            };
            errors.push(ValidationError::new(
                format!("sites[{i}].port"),
                format!("Port {port} is already used by a TCP proxy site at sites[{j}]{detail}"),
            ));
        }
    }
    let host = site.host.clone().unwrap_or_else(|| "*".to_string());
    if let Some(prev) = seen.insert((host.clone(), port), i) {
        errors.push(ValidationError::new(
            format!("sites[{i}]"),
            format!("Duplicate host+port '{host}:{port}' — already defined at sites[{prev}]"),
        ));
    }
}

pub(super) fn validate_no_duplicate_host_port(
    config: &AppConfig,
    errors: &mut Vec<ValidationError>,
) {
    // Ports claimed by TCP proxy sites — TCP binds the OS ports regardless of host, so no other TCP
    // or HTTP site may use a port inside a claimed range. A `udp` site binds a UDP socket, which is
    // a different OS port space: it may share a port *number* with a TCP or HTTP site (the HTTP/3
    // shape — HTTP/2 on TCP 443, QUIC on UDP 443) and is checked against other UDP sites only, whose
    // sockets would really collide on the bind.
    let mut tcp_claims: Vec<(SitePort, usize)> = Vec::new();
    let mut seen: BTreeMap<(String, u16), usize> = BTreeMap::new();
    let mut udp_claims: Vec<(SitePort, usize)> = Vec::new();

    for (i, site) in config.sites.iter().enumerate() {
        // A site may carry both transports (HTTP/2 on TCP and QUIC on UDP of one number): each claim is
        // checked in its own port space, and the HTTP listener check runs only when neither is present.
        let mut http_site = true;
        if site.tcp.is_some() {
            check_tcp_site_port_conflicts(i, tcp_claim(site), &tcp_claims, &seen, errors);
            tcp_claims.push((tcp_claim(site), i));
            http_site = false;
        }
        if site.udp.is_some() {
            check_udp_site_port_conflicts(i, udp_claim(site), &udp_claims, errors);
            udp_claims.push((udp_claim(site), i));
            http_site = false;
        }
        if http_site {
            check_http_site_port_conflicts(
                i,
                site,
                effective_port(site),
                &tcp_claims,
                &mut seen,
                errors,
            );
        }
    }
}

/// A `udp` site's UDP socket collides only with another `udp` site's: refuse overlapping claims
/// (a range against a range or a single port) at validation, as the bind would at start-up.
fn check_udp_site_port_conflicts(
    i: usize,
    claim: SitePort,
    claims: &[(SitePort, usize)],
    errors: &mut Vec<ValidationError>,
) {
    for (prev, j) in claims {
        if prev.overlaps(claim) {
            let detail = if prev.is_range() || claim.is_range() {
                format!(" (port {prev})")
            } else {
                String::new()
            };
            errors.push(ValidationError::new(
                format!("sites[{i}].port"),
                format!("Port {claim} is already used by a UDP proxy site at sites[{j}]{detail}"),
            ));
        }
    }
}

/// HTTP and TLS sites that share a port share its listener, and the PROXY protocol is read before the
/// site is known (before TLS or HTTP parsing), so they must agree on it: one with `proxyProtocol` and
/// one without, or two different blocks, could not both be honoured (issue #42). A `udp` site is
/// skipped: its UDP socket never shares a listener with an HTTP site (sharing a port *number* is the
/// HTTP/3 shape), two `udp` sites on one port are refused as an overlap, and a `udp` site reads its
/// policy from the site itself, per datagram (#757).
pub(super) fn validate_proxy_protocol_per_port(
    config: &AppConfig,
    errors: &mut Vec<ValidationError>,
) {
    let mut first: HashMap<u16, usize> = HashMap::new();
    for (i, site) in config.sites.iter().enumerate() {
        if site.tcp.is_some() || site.udp.is_some() {
            continue; // a tcp port is exclusive to its site (checked above); a udp site has its own socket
        }
        let port = effective_port(site);
        let Some(&j) = first.get(&port) else {
            first.insert(port, i);
            continue;
        };
        if !ProxyProtocolConfig::same_policy(
            config.sites[j].proxy_protocol.as_ref(),
            site.proxy_protocol.as_ref(),
        ) {
            errors.push(ValidationError::new(
                format!("sites[{i}].proxyProtocol"),
                format!(
                    "sites[{i}] and sites[{j}] share port {port}, so they must have the same proxyProtocol: it is read \
                     before TLS or HTTP parsing, when the site is not known yet"
                ),
            ));
        }
    }
}

/// Where the Admin API listens: the host and port of `global.admin.bind` when it parses, else the
/// documented default ([`DEFAULT_ADMIN_BIND`]). A forwardAuth URL must not point at it (#447, #470).
pub(super) fn admin_endpoint(config: &AppConfig) -> AdminEndpoint {
    let configured = config
        .global
        .as_ref()
        .and_then(|g| g.admin.as_ref())
        .and_then(|a| a.bind.as_deref())
        .and_then(split_bind);
    // The default is a constant with a port in it (`defaults.rs` pins that).
    configured
        .or_else(|| split_bind(DEFAULT_ADMIN_BIND))
        .unwrap_or(AdminEndpoint::on_port(2019))
}

/// Split a `global.admin.bind` value into its host and port: a socket address first (`192.0.2.10:2019`,
/// `[2001:db8::1]:2019` — the host is returned without brackets), else everything before the last `:` is the
/// host and what follows is the port.
///
/// The port is kept whenever the text after the last `:` parses, whatever the host looks like: the server binds
/// with `TcpListener::bind(&str)`, which splits at the last `:` the same way, so an unbracketed IPv6 bind such as
/// `::1:3000` really listens on port 3000 and the forwardAuth lint has to protect that port (the port rule of
/// #447 did; keeping it here is what stops #470 from being a regression). An empty host is dropped, not the port.
fn split_bind(bind: &str) -> Option<AdminEndpoint> {
    if let Ok(addr) = bind.parse::<std::net::SocketAddr>() {
        return Some(AdminEndpoint {
            host: Some(addr.ip().to_string()),
            port: addr.port(),
        });
    }
    let (host, port) = bind.rsplit_once(':')?;
    Some(AdminEndpoint {
        host: (!host.is_empty()).then(|| host.to_owned()),
        port: port.parse().ok()?,
    })
}

/// `global.workers: 0` used to be silently inert (issue #226 — the field was
/// parsed but never applied), so a typo'd `0` had no real effect. Now that it
/// actually reaches Pingora's `ServerConf.threads`, `0` would mean the server
/// spawns no worker threads at all — reject it at validate-time rather than
/// let it reach `Server::new_with_opt_and_conf` (found by CodeRabbit/Gitar
/// review on the #226 fix itself).
pub(super) fn validate_global(config: &AppConfig, errors: &mut Vec<ValidationError>) {
    if let Some(workers) = config.global.as_ref().and_then(|g| g.workers) {
        if workers == 0 {
            errors.push(ValidationError::new(
                "global.workers",
                "must be greater than 0 (0 would run the server with no worker threads)",
            ));
        }
    }
    // Pingora hard-codes the listen backlog (65535, `pingora-core` `l4.rs`) and exposes no setting, so the
    // field has no effect. A warning, not an error, so existing configs keep starting (issue #490).
    if config.global.as_ref().is_some_and(|g| g.backlog.is_some()) {
        errors.push(ValidationError::warning(
            "global.backlog",
            "global.backlog is ignored: Pingora fixes the listen backlog at 65535 and offers no way to change it. \
             Remove the field.",
        ));
    }
    // An empty token string is not "no token" (`None`, the unauthenticated case): the bearer layer compares in
    // constant time and a request without an `Authorization` header is an empty `provided` string, so
    // `token: ""` matches it and authenticates every request — which is exactly what an unresolved `$ADMIN_TOKEN`
    // expands to. Reject it outright, like `metrics.token` (issue #480).
    let admin_token = config
        .global
        .as_ref()
        .and_then(|g| g.admin.as_ref())
        .and_then(|a| a.token.as_deref());
    if admin_token == Some("") {
        errors.push(ValidationError::new(
            "global.admin.token",
            "global.admin.token must not be an empty string — an empty token matches a request with no \
             Authorization header at all, authenticating every request. Omit the field entirely to leave \
             the Admin API unauthenticated, or set a real token (an unset `$VAR` expands to an empty string).",
        ));
    }
}

/// A `tcp` site binds its ports before the Admin API binds its own: a range that contains the admin
/// port would make the start-up fail (or, reordered, steal the port), so it is refused here.
pub(super) fn validate_admin_port_free(config: &AppConfig, errors: &mut Vec<ValidationError>) {
    // The Admin HTTP server binds only when `global.admin.bind` is set (`run_server` in `server/builder.rs`,
    // `AdminApiService::started` in `admin/api.rs`); without `bind` (or on ephemeral port `0`) nothing claims
    // that port on the host.
    let Some(bind) = config
        .global
        .as_ref()
        .and_then(|g| g.admin.as_ref())
        .and_then(|a| a.bind.as_deref())
    else {
        return;
    };
    let Some(AdminEndpoint { port, .. }) = split_bind(bind) else {
        return;
    };
    if port == 0 {
        return;
    }
    for (claim, i) in tcp_claims(config) {
        if claim.contains(port) {
            let message = if claim.is_range() {
                format!(
                    "the Admin API port {port} is inside the TCP proxy port range {claim}: the Admin API could not bind. \
                     Move the range or set global.admin.bind to a port outside it"
                )
            } else {
                format!(
                    "the Admin API port {port} is already claimed by this TCP proxy site: the Admin API could not bind. \
                     Move the site's port or set global.admin.bind to another port"
                )
            };
            errors.push(ValidationError::new(format!("sites[{i}].port"), message));
        }
    }
}

pub(super) fn validate_http_redirect_ports(config: &AppConfig, errors: &mut Vec<ValidationError>) {
    let claims = tcp_claims(config);
    let mut seen: HashMap<u16, usize> = HashMap::new();
    for (i, site) in config.sites.iter().enumerate() {
        if let Some(tls) = &site.tls {
            if let Some(port) = tls.http_redirect_port {
                if let Some(prev) = seen.insert(port, i) {
                    errors.push(ValidationError::new(
                        format!("sites[{i}].tls.httpRedirectPort"),
                        format!(
                            "HTTP port {port} already redirects to HTTPS at \
                             sites[{prev}].tls.httpRedirectPort"
                        ),
                    ));
                }
                for (claim, j) in &claims {
                    if claim.contains(port) {
                        errors.push(ValidationError::new(
                            format!("sites[{i}].tls.httpRedirectPort"),
                            format!(
                                "HTTP redirect port {port} is inside the TCP proxy port {claim} of sites[{j}]: \
                                 both would bind it"
                            ),
                        ));
                    }
                }
            }
        }
    }
}
