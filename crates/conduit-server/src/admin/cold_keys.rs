//! The keyed views of a config that `detect_cold_changes` (in `api.rs`) compares between the running and the reloaded
//! config: one entry per port or host, so a block added, removed or changed on a site is seen as one change.

/// The `tcp` block of every TCP site, by every port it listens on (a range site claims one entry per port, so
/// growing or shrinking the range is seen as ports added and removed; the first site wins for a repeated port).
pub(super) fn tcp_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, &crate::config::schema::TcpConfig> {
    let mut out = std::collections::BTreeMap::new();
    for site in &cfg.sites {
        if let Some(tcp) = site.tcp.as_ref() {
            let claim = site
                .port
                .unwrap_or_else(|| crate::config::schema::SitePort::single(80));
            for p in claim.ports() {
                out.entry(p).or_insert(tcp);
            }
        }
    }
    out
}

/// The `udp` block of every UDP site, by every port it listens on (same shape as [`tcp_by_port`]): the whole
/// block is cold, because the UDP services — sockets, session tables and limits — are built once, at start.
pub(super) fn udp_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, &crate::config::schema::UdpConfig> {
    let mut out = std::collections::BTreeMap::new();
    for site in &cfg.sites {
        if let Some(udp) = site.udp.as_ref() {
            let claim = site
                .port
                .unwrap_or_else(|| crate::config::schema::SitePort::single(80));
            for p in claim.ports() {
                out.entry(p).or_insert(udp);
            }
        }
    }
    out
}

/// The first port of the claim that owns every port of one of the relay sites (`block` tells `tcp` from `udp`):
/// one service is registered per site, with its own limits, so folding two sites into a range — or cutting a
/// range into sites — with identical blocks moves a port between services, which the per-port block comparison
/// alone cannot see. Whether a port whose group key changed really moved is `group_changed`'s call: an edited
/// range (grown or shrunk into ports nothing else claims) changes this map for every kept port without moving
/// any of them.
fn group_by_port(
    cfg: &crate::config::schema::AppConfig,
    block: fn(&crate::config::schema::SiteConfig) -> bool,
) -> std::collections::BTreeMap<u16, u16> {
    let mut out = std::collections::BTreeMap::new();
    for site in &cfg.sites {
        if block(site) {
            let claim = site
                .port
                .unwrap_or_else(|| crate::config::schema::SitePort::single(80));
            for p in claim.ports() {
                out.entry(p).or_insert(claim.first());
            }
        }
    }
    out
}

/// [`group_by_port`] for the `tcp` sites.
pub(super) fn tcp_group_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, u16> {
    group_by_port(cfg, |site| site.tcp.is_some())
}

/// [`group_by_port`] for the `udp` sites.
pub(super) fn udp_group_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, u16> {
    group_by_port(cfg, |site| site.udp.is_some())
}

/// The claim that owns every port of one of the relay sites, by port: `port -> the whole `SitePort` (a range
/// or a single port) of the site that claims it` (the first site wins for a repeated port). `group_changed`
/// compares the two claims of a port to tell a range that was merely edited from ports that moved between
/// services.
fn claim_by_port(
    cfg: &crate::config::schema::AppConfig,
    block: fn(&crate::config::schema::SiteConfig) -> bool,
) -> std::collections::BTreeMap<u16, crate::config::schema::SitePort> {
    let mut out = std::collections::BTreeMap::<u16, crate::config::schema::SitePort>::new();
    for site in &cfg.sites {
        if block(site) {
            let claim = site
                .port
                .unwrap_or_else(|| crate::config::schema::SitePort::single(80));
            for p in claim.ports() {
                out.entry(p).or_insert(claim);
            }
        }
    }
    out
}

/// [`claim_by_port`] for the `tcp` sites.
pub(super) fn tcp_claim_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, crate::config::schema::SitePort> {
    claim_by_port(cfg, |site| site.tcp.is_some())
}

/// [`claim_by_port`] for the `udp` sites.
pub(super) fn udp_claim_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, crate::config::schema::SitePort> {
    claim_by_port(cfg, |site| site.udp.is_some())
}

/// `true` when reloading makes `port` belong to another relay service than it does now (a `tcp` or a `udp`
/// one; the two never mix, their group maps are compared per block).
///
/// Editing a range — growing or shrinking it into ports nothing else claims — moves no port between services:
/// the kept ports keep their service, and the added ones are new listeners a restart must build anyway. Ports
/// do move when sites are folded into a range or a range is cut into sites, and when a vanished site's ports
/// are kept by another: the port's other config side claims it for a different service, which changes the
/// admission (`maxConnections` counts the whole service) the port lives under.
pub(super) fn group_changed(
    old_group: &std::collections::BTreeMap<u16, u16>,
    old_claims: &std::collections::BTreeMap<u16, crate::config::schema::SitePort>,
    new_group: &std::collections::BTreeMap<u16, u16>,
    new_claims: &std::collections::BTreeMap<u16, crate::config::schema::SitePort>,
    port: u16,
) -> bool {
    let old_claim = old_claims.get(&port).copied();
    let new_claim = new_claims.get(&port).copied();
    if old_claim == new_claim {
        return false;
    }
    // A port one config does not claim (it is new, or it was dropped) sits with the service of the claim that
    // overlaps its other side: the same site with an edited range. Without this, a pure growth would be read
    // as if every port of the range had moved into a brand-new service.
    let old_claim = old_claim.or_else(|| {
        let new = new_claim?;
        old_claims.values().find(|o| o.overlaps(new)).copied()
    });
    let new_claim = new_claim.or_else(|| {
        let old = old_claim?;
        new_claims.values().find(|n| n.overlaps(old)).copied()
    });
    // Ports the service's claim gains or loses across the reload; one the other config gives to any service
    // changed hands.
    let mut gained = new_claim
        .into_iter()
        .flat_map(|n| n.ports())
        .filter(|p| !old_claim.is_some_and(|o| o.contains(*p)));
    let mut lost = old_claim
        .into_iter()
        .flat_map(|o| o.ports())
        .filter(|p| !new_claim.is_some_and(|n| n.contains(*p)));
    gained.any(|p| old_group.contains_key(&p)) || lost.any(|p| new_group.contains_key(&p))
}

/// The `tls.clientAuth` rules that can decide an HTTP listener's client-certificate rule, by port, in config order: those
/// of the HTTP sites on the port with `acme` and of the first one with a complete manual cert and key. The listener takes
/// the rule of the first site that has a certificate when it is built (`classify_site_port` in `listeners.rs`); a manual
/// site always has one, so sites after it never matter (a second host with its own certificate stays a hot reload), while
/// an ACME site only maybe does (that is known at run time), so each ACME site before it is watched too.
pub(super) fn https_client_auth_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, Vec<Option<&crate::config::schema::TlsClientAuth>>> {
    let mut out: std::collections::BTreeMap<
        u16,
        Vec<Option<&crate::config::schema::TlsClientAuth>>,
    > = std::collections::BTreeMap::new();
    let mut decided = std::collections::BTreeSet::new();
    for site in cfg.sites.iter().filter(|s| s.tcp.is_none()) {
        let port = site.port_or(if site.tls.is_some() { 443 } else { 80 });
        let rules = out.entry(port).or_default();
        let Some(t) = site.tls.as_ref() else {
            continue;
        };
        if decided.contains(&port) {
            continue;
        }
        let manual = t.acme.is_none() && t.cert.is_some() && t.key.is_some();
        if t.acme.is_some() || manual {
            rules.push(t.client_auth.as_ref());
        }
        if manual {
            decided.insert(port);
        }
    }
    out
}

/// The `tls` block of every TCP site that has one (a TCP site that terminates TLS), by every port it listens on: the
/// certificate, the key and the client-certificate rule are loaded once, when the listener is built.
pub(super) fn tcp_tls_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, &crate::config::schema::TlsConfig> {
    let mut out = std::collections::BTreeMap::new();
    for site in &cfg.sites {
        if let (Some(_), Some(tls)) = (site.tcp.as_ref(), site.tls.as_ref()) {
            let claim = site
                .port
                .unwrap_or_else(|| crate::config::schema::SitePort::single(80));
            for p in claim.ports() {
                out.entry(p).or_insert(tls);
            }
        }
    }
    out
}

/// The `proxyProtocol` block of every site that has one, by every port it listens on (the first site wins for a
/// repeated port; validation requires sites that share a port to agree).
pub(super) fn proxy_protocol_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, &crate::config::schema::ProxyProtocolConfig> {
    let mut out = std::collections::BTreeMap::new();
    for site in &cfg.sites {
        if let Some(pp) = site.proxy_protocol.as_ref() {
            let claim = site.port.unwrap_or_else(|| {
                crate::config::schema::SitePort::single(if site.tls.is_some() { 443 } else { 80 })
            });
            for p in claim.ports() {
                out.entry(p).or_insert(pp);
            }
        }
    }
    out
}

/// The `tls.acme` block of every site that has one, by the site's `host` (the first site wins for a repeated host).
pub(super) fn acme_by_host(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<String, &crate::config::schema::AcmeConfig> {
    let mut out = std::collections::BTreeMap::new();
    for site in &cfg.sites {
        if let (Some(host), Some(acme)) = (
            site.host.as_ref(),
            site.tls.as_ref().and_then(|t| t.acme.as_ref()),
        ) {
            out.entry(host.clone()).or_insert(acme);
        }
    }
    out
}
