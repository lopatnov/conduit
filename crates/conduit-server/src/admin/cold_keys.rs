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
/// repeated port; validation requires sites that share a port to agree). The key carries the transport: a `udp`
/// listener and an HTTP listener on one port number are two sockets with two policies, and a change on one of
/// them must not be masked by the other's.
pub(super) fn proxy_protocol_by_port(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<(bool, u16), &crate::config::schema::ProxyProtocolConfig> {
    let mut out = std::collections::BTreeMap::new();
    for site in &cfg.sites {
        if let Some(pp) = site.proxy_protocol.as_ref() {
            let claim = site.port.unwrap_or_else(|| {
                crate::config::schema::SitePort::single(if site.tls.is_some() { 443 } else { 80 })
            });
            let udp = site.udp.is_some();
            let tcp = site.tcp.is_some();
            for p in claim.ports() {
                out.entry((udp, p)).or_insert(pp);
                // A combined site claims the port for both transports, and each service — the udp one
                // and the tcp one — takes the hook when it is built at start-up: track them under their
                // own keys, or folding two single-transport sites into one combined site with the same
                // policy would look identical to the running services and skip the cold report.
                if tcp && udp {
                    out.entry((false, p)).or_insert(pp);
                }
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

/// Return the list of field paths that changed between `old` and `new` and
/// require a server restart (cold fields).
///
/// Cold fields: `global.workers`, `global.shutdownTimeoutSecs`, `global.admin.bind`, `global.redis.url`,
/// the set of bound listener ports, each port's `tls.cert`/`tls.key`/`tls.clientAuth`, every field of a site's `tls.acme`, the `tcp`
/// block and the `tls` block of every TCP site and the `udp` block of every UDP site (those services are
/// registered once, at start).
pub(crate) fn detect_cold_changes(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
) -> Vec<String> {
    detect_cold_changes_in(
        old,
        new,
        conduit_config_core::scheme::redis_url_env().as_deref(),
    )
}

/// [`detect_cold_changes`] with the value of `CONDUIT_REDIS_URL` given: read once, so both configs see the same one.
/// One cold check per site kind and shared block, each in its own function: every section compares two maps keyed
/// the way the running service reads the config, and no section depends on another's result.
pub(crate) fn detect_cold_changes_in(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
    env_url: Option<&str>,
) -> Vec<String> {
    let mut cold = Vec::new();
    cold_globals(old, new, env_url, &mut cold);
    cold_listeners(old, new, &mut cold);
    cold_client_auth(old, new, &mut cold);
    cold_tcp_sites(old, new, &mut cold);
    cold_udp_sites(old, new, &mut cold);
    cold_tcp_tls(old, new, &mut cold);
    cold_proxy_protocol(old, new, &mut cold);
    cold_acme(old, new, &mut cold);
    cold
}

/// `global.workers` / `global.shutdownTimeoutSecs` / `global.admin.bind` and `global.redis.url`.
fn cold_globals(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
    env_url: Option<&str>,
    cold: &mut Vec<String>,
) {
    let old_g = old.global.as_ref();
    let new_g = new.global.as_ref();
    if old_g.and_then(|g| g.workers) != new_g.and_then(|g| g.workers) {
        cold.push("global.workers".to_string());
    }
    if old_g.and_then(|g| g.shutdown_timeout_secs) != new_g.and_then(|g| g.shutdown_timeout_secs) {
        cold.push("global.shutdownTimeoutSecs".to_string());
    }
    let old_bind = old_g
        .and_then(|g| g.admin.as_ref())
        .and_then(|a| a.bind.as_deref());
    let new_bind = new_g
        .and_then(|g| g.admin.as_ref())
        .and_then(|a| a.bind.as_deref());
    if old_bind != new_bind {
        cold.push("global.admin.bind".to_string());
    }
    // The one Redis connection of the process is made at start-up from the operator's address (issue #760): a
    // changed `global.redis.url` would leave every store named `redis` on the old address. Compared as resolved
    // (file value, else `CONDUIT_REDIS_URL`), so a change the environment overrides is not reported.
    if crate::config::rate_limit_scan::operator_redis_address_in(old, env_url)
        != crate::config::rate_limit_scan::operator_redis_address_in(new, env_url)
    {
        cold.push("global.redis.url".to_string());
    }
}

/// The set of bound ports and each port's TLS cert/key.
fn cold_listeners(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
    cold: &mut Vec<String>,
) {
    // Listeners: the set of bound ports and each port's TLS cert/key. Sites are matched by listener,
    // not by position, so adding, removing or reordering sites on already-bound ports is hot (a
    // Kubernetes list is sorted by name, so a position-based check rejected every CRD add/delete).
    let old_l = bound_listeners(old);
    let new_l = bound_listeners(new);
    for port in old_l
        .keys()
        .chain(new_l.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        match (old_l.get(port), new_l.get(port)) {
            (Some(_), None) | (None, Some(_)) => cold.push(format!("listeners[{port}].port")),
            (Some((oc, ok)), Some((nc, nk))) => {
                if oc != nc {
                    cold.push(format!("listeners[{port}].tls.cert"));
                }
                if ok != nk {
                    cold.push(format!("listeners[{port}].tls.key"));
                }
            }
            (None, None) => {}
        }
    }
}

/// `tls.clientAuth` of the HTTP listeners.
fn cold_client_auth(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
    cold: &mut Vec<String>,
) {
    // `tls.clientAuth` of an HTTP listener is loaded into it when it is built: a reload that adds, drops or changes the rule
    // would otherwise keep the old one (a client certificate still required, or still not) without a word.
    let old_ca = https_client_auth_by_port(old);
    let new_ca = https_client_auth_by_port(new);
    for (port, old_rule) in &old_ca {
        if let Some(new_rule) = new_ca.get(port) {
            if old_rule != new_rule {
                cold.push(format!("listeners[{port}].tls.clientAuth"));
            }
        }
    }
}

/// The `tcp` block of every TCP site, with the service-group movement.
fn cold_tcp_sites(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
    cold: &mut Vec<String>,
) {
    // TCP sites: the services are registered once, at start, with their `tcp` block, so adding, removing or changing
    // one (its targets, limits or timeouts) would silently keep the old behaviour until a restart (issue #757). The
    // service group rides along: folding sites into a range (or the other way) with identical blocks keeps every
    // port's block, yet the running services — each with its own limits — no longer match the config. A range
    // merely grown or shrunk into ports nothing else claims moves no port between services, so only its added and
    // removed ports are reported.
    let old_t = tcp_by_port(old);
    let new_t = tcp_by_port(new);
    let old_g = tcp_group_by_port(old);
    let new_g = tcp_group_by_port(new);
    let old_c = tcp_claim_by_port(old);
    let new_c = tcp_claim_by_port(new);
    for port in old_t
        .keys()
        .chain(new_t.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if old_t.get(port) != new_t.get(port)
            || group_changed(&old_g, &old_c, &new_g, &new_c, *port)
        {
            cold.push(format!("sites[port {port}].tcp"));
        }
    }
}

/// The `udp` block of every UDP site.
fn cold_udp_sites(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
    cold: &mut Vec<String>,
) {
    // UDP sites: same reasoning as the TCP ones — the datagram services are registered once, at start, with
    // their `udp` block (its targets, limits, timeouts and `dtls` certificate), so adding, removing or
    // changing one would silently keep the old behaviour until a restart (issue #757).
    let old_u = udp_by_port(old);
    let new_u = udp_by_port(new);
    let old_ug = udp_group_by_port(old);
    let new_ug = udp_group_by_port(new);
    let old_uc = udp_claim_by_port(old);
    let new_uc = udp_claim_by_port(new);
    for port in old_u
        .keys()
        .chain(new_u.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if old_u.get(port) != new_u.get(port)
            || group_changed(&old_ug, &old_uc, &new_ug, &new_uc, *port)
        {
            cold.push(format!("sites[port {port}].udp"));
        }
    }
}

/// The `tls` block of every TCP site.
fn cold_tcp_tls(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
    cold: &mut Vec<String>,
) {
    // `tls` of a TCP site: the certificate, the key and `clientAuth` are loaded when its listener is built (issue #757).
    let old_tt = tcp_tls_by_port(old);
    let new_tt = tcp_tls_by_port(new);
    for port in old_tt
        .keys()
        .chain(new_tt.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if old_tt.get(port) != new_tt.get(port) {
            cold.push(format!("sites[port {port}].tls"));
        }
    }
}

/// `proxyProtocol` of the listeners and of the passthrough services.
fn cold_proxy_protocol(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
    cold: &mut Vec<String>,
) {
    // `proxyProtocol`: the pre-handshake hook of HTTPS listeners, the pre-HTTP hook of plain listeners and the accept side
    // of tcp services are built at start, so a new list of trusted sources would keep the old one (and a removed block
    // would keep requiring the header) until a restart (issues #42 and #757).
    let old_p = proxy_protocol_by_port(old);
    let new_p = proxy_protocol_by_port(new);
    for (udp, port) in old_p
        .keys()
        .chain(new_p.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if !crate::config::schema::ProxyProtocolConfig::same_policy(
            old_p.get(&(*udp, *port)).copied(),
            new_p.get(&(*udp, *port)).copied(),
        ) {
            let space = if *udp { "udp port" } else { "port" };
            cold.push(format!("sites[{space} {port}].proxyProtocol"));
        }
    }
}

/// Every field of a site's `tls.acme`.
fn cold_acme(
    old: &crate::config::schema::AppConfig,
    new: &crate::config::schema::AppConfig,
    cold: &mut Vec<String>,
) {
    // `tls.acme`: every field is read when the certificate is ordered at start-up and by the renewal loop, which
    // a reload does not restart (issue #555). A change here would silently keep the old account, directory,
    // storage directory or contact. Sites are matched by `host`, the name the certificate is ordered for.
    let old_a = acme_by_host(old);
    let new_a = acme_by_host(new);
    for host in old_a
        .keys()
        .chain(new_a.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        match (old_a.get(host), new_a.get(host)) {
            (Some(o), Some(n)) => {
                for (name, changed) in [
                    ("email", o.email != n.email),
                    ("directory", o.directory != n.directory),
                    ("storage", o.storage != n.storage),
                    ("challenge", o.challenge != n.challenge),
                    ("profile", o.profile != n.profile),
                ] {
                    if changed {
                        cold.push(format!("sites[{host}].tls.acme.{name}"));
                    }
                }
            }
            (Some(_), None) | (None, Some(_)) => cold.push(format!("sites[{host}].tls.acme")),
            (None, None) => {}
        }
    }
}
/// with a complete manual cert/key pair decides its TLS material, even when a plain or ACME site
/// comes earlier (as `classify_site_port` does); a port without one is `(None, None)`. TCP-proxy and
/// UDP sites manage their own sockets, and a change to one is reported through its `tcp`/`udp` block.
fn bound_listeners(
    cfg: &crate::config::schema::AppConfig,
) -> std::collections::BTreeMap<u16, (Option<String>, Option<String>)> {
    let mut out: std::collections::BTreeMap<u16, (Option<String>, Option<String>)> =
        std::collections::BTreeMap::new();
    for site in cfg
        .sites
        .iter()
        .filter(|s| s.tcp.is_none() && s.udp.is_none())
    {
        let port = site.port_or(if site.tls.is_some() { 443 } else { 80 });
        let entry = out.entry(port).or_default();
        if entry.0.is_none() {
            if let Some(t) = site.tls.as_ref() {
                if let (Some(cert), Some(key)) = (&t.cert, &t.key) {
                    *entry = (Some(cert.clone()), Some(key.clone()));
                }
            }
        }
    }
    out
}
