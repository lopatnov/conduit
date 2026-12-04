//! The UDP datagram proxy service registration: the sockets of every `udp` site are bound here, at start-up,
//! and one Pingora background service drives them (Pingora 0.9 has no UDP listener of its own).

use conduit_udp::proxy::{PortBinding, PortSpec, SiteShared, UdpProxyService};
use conduit_udp::proxy_protocol::ProxyPolicy;
use pingora_core::services::background::background_service;

use std::sync::Arc;

use crate::config::schema::AppConfig;
use pingora_core::server::Server;

/// Register the UDP datagram proxy service for the sites with a `udp` block. The sockets are bound here,
/// synchronously, so a busy or unbindable port fails the start-up with a clear error, before any task exists
/// to race for it (as a TCP listener's does). One background service drives every bound port.
///
/// A site with `udp.dtls` in a build without the `dtls` feature is refused instead of served in the clear:
/// downgrading DTLS to plaintext is not a warning, it is a different port.
///
/// Returns the ports that were bound.
#[cfg(feature = "udp")]
pub(super) fn register_udp_proxy_services(
    config: &AppConfig,
    server: &mut Server,
) -> anyhow::Result<Vec<u16>> {
    let mut bound = Vec::new();
    let mut bindings = Vec::new();
    for (site_index, site) in config.sites.iter().enumerate() {
        let Some(ref udp_cfg) = site.udp else {
            continue;
        };
        let claim = site
            .port
            .unwrap_or_else(|| crate::config::schema::SitePort::single(80));
        if udp_cfg.targets.is_empty() {
            tracing::warn!(
                "UDP site on port {claim} has no targets — skipped",
                claim = claim
            );
            continue;
        }
        #[cfg(not(feature = "udp-dtls"))]
        if udp_cfg.dtls.is_some() {
            anyhow::bail!(
                "site {site_index} on port {claim} sets udp.dtls but Conduit was compiled without \
                 the `dtls` feature: the port would serve plaintext where DTLS was asked for — \
                 recompile with `--features udp-dtls`",
                claim = claim
            );
        }
        // The header policy is read from the site itself (not found by the port, as the HTTP and TLS
        // listeners do), so a range of ports shares one policy with no port-0 problem.
        let proxy_policy = site.proxy_protocol.as_ref().map(|pp| ProxyPolicy {
            trusted_sources: pp.trusted_sources.clone(),
            max_header_bytes: pp.header_cap(),
        });
        // The DTLS terminator is built here, synchronously, so a bad certificate or key pair fails
        // the start-up with a clear error, as a busy port does. Validation refuses a `dtls` block
        // without cert and key; the check here is the second guard, so the port cannot come up
        // plaintext.
        #[cfg(feature = "udp-dtls")]
        let crypto: Option<std::sync::Arc<dyn conduit_udp::crypto::PortCrypto>> = match &udp_cfg
            .dtls
        {
            None => None,
            Some(dtls) => {
                let (Some(cert), Some(key)) = (&dtls.cert, &dtls.key) else {
                    anyhow::bail!(
                            "site {site_index} on port {claim} has a udp.dtls block without cert and key: not serving it as plaintext",
                            claim = claim
                        );
                };
                Some(conduit_udp::dtls::DtlsTerminator::new(cert, key)?)
            }
        };
        #[cfg(not(feature = "udp-dtls"))]
        let crypto: Option<std::sync::Arc<dyn conduit_udp::crypto::PortCrypto>> = None;
        // The session caps and the per-IP rate limit are site-wide: one shared table and limiter for every
        // port of the claim, so a range of ports does not multiply them.
        let shared = SiteShared::new(udp_cfg);
        for port in claim.ports() {
            let socket = std::net::UdpSocket::bind(("0.0.0.0", port)).map_err(|e| {
                anyhow::anyhow!("failed to bind UDP port {port} for a udp site: {e}")
            })?;
            let spec = Arc::new(PortSpec::with_shared(
                site_index,
                port,
                udp_cfg,
                proxy_policy.clone(),
                crypto.clone(),
                &shared,
            ));
            bindings.push(PortBinding {
                std_socket: socket,
                spec,
            });
        }
        bound.extend(claim.ports());
        tracing::info!(
            port = %claim,
            targets = udp_cfg.targets.join(", "),
            dtls = udp_cfg.dtls.is_some(),
            "UDP proxy service registered"
        );
    }
    if !bindings.is_empty() {
        server.add_service(background_service(
            "udp-proxy",
            UdpProxyService::new(bindings),
        ));
    }
    Ok(bound)
}
