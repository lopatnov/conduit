// Shared test-infrastructure module included via `mod common;` by ~40
// separate integration-test binaries. Each binary only calls the subset of
// this API it needs, so any individual item can legitimately look "unused"
// from a single binary's own dead-code analysis even though it's exercised
// by others — see e.g. `start_minimal`/`admin_url` (health_and_admin.rs,
// upstream_health.rs), `rewrite_config`/`reload` (security.rs, hot_reload.rs).
#![allow(dead_code)]

// Every integration-test binary runs on the allocator the built binary uses (`src/main.rs`: mimalloc secure by
// default, jemalloc when `--features jemalloc` is set): the tests drive the real `conduit` process, and the driver
// allocates the same way (config parsing, buffers), so secure mode's double-free detection sees the test code as
// well. A `--no-default-features` test build keeps the system allocator, matching the binary it builds.
#[cfg(all(feature = "mimalloc", not(feature = "jemalloc")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// A running conduit server process managed for a test.
pub struct TestServer {
    child: Child,
    pub port: u16,
    pub admin_port: u16,
    /// Path to the config file — used by `rewrite_config` + `reload`.
    pub cfg_path: PathBuf,
    /// Where the server's stderr goes (a panic of one of its services, a failed bind): shown when a test fails.
    log_path: PathBuf,
    _dir: tempfile::TempDir,
}

impl TestServer {
    /// Start conduit with a minimal config on OS-assigned ports.
    pub fn start_minimal() -> Self {
        let port = free_port();
        let admin_port = free_port();
        // Use the full AppConfig form so that `global.admin.bind` is honoured.
        // The single-site shorthand parses as SiteConfig and ignores `global`.
        Self::start_with_config(
            port,
            admin_port,
            serde_json::json!({
                "global": { "admin": { "bind": format!("127.0.0.1:{admin_port}") } },
                "sites": [{ "port": port }]
            }),
        )
    }

    pub fn start_with_config(port: u16, admin_port: u16, config: serde_json::Value) -> Self {
        Self::start_attempt(port, admin_port, config, 1)
    }

    /// One start. The ports come from the caller (they are inside its config), so when the server cannot bind one of
    /// them, which happens when a port that was free a moment ago was taken in between, or a previous server is
    /// still closing it, the only thing to do is to try the same ports once more after a short wait (issue #677).
    /// Any other failure panics at once with the server's own stderr, so that the next flake explains itself.
    fn start_attempt(port: u16, admin_port: u16, config: serde_json::Value, attempt: u32) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("conduit.json");
        std::fs::write(&cfg_path, config.to_string()).expect("write config");
        let log_path = dir.path().join("stderr.log");
        let log = std::fs::File::create(&log_path).expect("stderr log");

        let binary = env!("CARGO_BIN_EXE_conduit");
        let child = Command::new(binary)
            .arg("--config")
            .arg(&cfg_path)
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn conduit");

        let mut server = TestServer {
            child,
            port,
            admin_port,
            cfg_path: cfg_path.clone(),
            log_path,
            _dir: dir,
        };
        match server.wait_ready(
            requires_mtls(&config),
            requires_raw_tcp(&config, port),
            requires_raw_udp(&config, port),
        ) {
            Ok(()) => server,
            Err(why) => {
                let log = server.stderr_tail();
                let bind_failure = [
                    "Failed to build listeners",
                    "Address already in use",
                    "os error 10048",
                    "os error 10013",
                ]
                .iter()
                .any(|marker| log.contains(marker));
                if bind_failure && attempt == 1 {
                    drop(server);
                    std::thread::sleep(Duration::from_millis(500));
                    return Self::start_attempt(port, admin_port, config, attempt + 1);
                }
                panic!("{why}\n--- server stderr (tail) ---\n{log}");
            }
        }
    }

    /// The last part of what the server wrote to stderr: the panic of one of its services, a failed bind.
    pub fn stderr_tail(&self) -> String {
        let text = std::fs::read_to_string(&self.log_path).unwrap_or_default();
        let start = text.len().saturating_sub(3000);
        let start = (start..=text.len())
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(text.len());
        text[start..].to_owned()
    }

    /// Block until both the proxy and admin API respond; `Err` (with the reason) when the server exits or the
    /// deadline passes.
    ///
    /// Tries both `http://` and `https://` (with cert validation disabled) on
    /// the proxy port so TLS and non-TLS sites are handled transparently.
    ///
    /// `mtls_required`/`raw_tcp` narrow the proxy probe to accept a bare TCP
    /// connect as evidence of readiness — see `probe_proxy`'s doc comment for
    /// why this can't be a blanket fallback for every config, and why the two
    /// cases are kept distinct rather than folded into one bool: an
    /// mTLS-required site still answers *some* app-layer protocol (HTTPS,
    /// just correctly rejected pre-handshake without a client cert) so it's
    /// fine to still attempt the HTTP/HTTPS probes first, whereas a `tcp:`
    /// site speaks no HTTP/TLS at all — issuing a `reqwest::blocking::get`
    /// against it has no shorter timeout than the request itself and is a
    /// real connection accepted by the TCP proxy (consuming a round-robin
    /// slot), so that site skips straight to the bare connect instead.
    ///
    /// `raw_udp` (a `sites[].udp` site on this port) has no probe at all: a
    /// UDP "connect" always succeeds and a datagram probe would be relayed
    /// to the site's real upstream. The sockets were bound synchronously
    /// before the server started (a failed bind exits the process, which the
    /// liveness check catches), so the admin endpoint answering is the
    /// readiness evidence.
    fn wait_ready(
        &mut self,
        mtls_required: bool,
        raw_tcp: bool,
        raw_udp: bool,
    ) -> Result<(), String> {
        let health_http = format!("http://127.0.0.1:{}/__health__", self.port);
        let health_https = format!("https://127.0.0.1:{}/__health__", self.port);
        let admin_url = format!("http://127.0.0.1:{}/status", self.admin_port);

        // Insecure client for self-signed certs used in TLS tests.
        let insecure = reqwest::blocking::Client::builder()
            .danger_accept_invalid_certs(true)
            .no_proxy()
            .build()
            .expect("insecure client");

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut proxy_ok = false;
        let mut admin_ok = false;
        loop {
            // Detect premature server exit (e.g. failed port bind) before the
            // deadline so we get a clear message rather than a timeout or a
            // misleading "Connection refused" in the test body.
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    return Err(format!(
                        "conduit server exited prematurely with {status} (proxy_ok={proxy_ok}, admin_ok={admin_ok})"
                    ))
                }
                Ok(None) => {} // still running — continue polling
                Err(e) => panic!("could not check server liveness: {e}"),
            }

            if !proxy_ok
                && probe_proxy(
                    &health_http,
                    &health_https,
                    &insecure,
                    self.port,
                    mtls_required,
                    raw_tcp,
                )
            {
                proxy_ok = true;
            }
            if !admin_ok && probe_admin(&admin_url) {
                admin_ok = true;
            }
            if raw_udp && admin_ok {
                proxy_ok = true;
            }
            if proxy_ok && admin_ok {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!(
                    "server did not become ready within 30 seconds (proxy={proxy_ok}, admin={admin_ok})"
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn admin_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.admin_port)
    }

    /// Overwrite the config file on disk with a new JSON value.
    ///
    /// Call [`Self::reload`] afterwards to apply the change.
    pub fn rewrite_config(&self, config: serde_json::Value) {
        std::fs::write(&self.cfg_path, config.to_string()).expect("rewrite config");
    }

    /// POST to `POST /reload` and return the parsed JSON response.
    pub fn reload(&self) -> serde_json::Value {
        let client = local_client();
        client
            .post(self.admin_url("/reload"))
            .send()
            .expect("POST /reload")
            .json()
            .expect("JSON response from /reload")
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

/// Return `true` when an HTTP response status counts as "server ready".
///
/// Accepts 2xx, 401 (auth-protected health), and 403 (IP-filter tests that
/// deny 127.0.0.1).  Connection errors return `false` so polling continues.
fn is_ready_status(r: reqwest::blocking::Response) -> bool {
    let s = r.status().as_u16();
    r.status().is_success() || s == 401 || s == 403
}

/// Poll both the HTTP and HTTPS health endpoints once.
///
/// Returns `true` if either endpoint replies with a "ready" status.
///
/// When `raw_tcp` is `true` (a `sites[].tcp` site on this exact port), skips
/// the HTTP/HTTPS probes entirely and goes straight to a bare TCP connect —
/// such a site speaks no HTTP/TLS at all, so a `reqwest::blocking::get`
/// against it is a real connection the TCP proxy accepts and relays bytes
/// for (consuming a round-robin slot) with no shorter timeout than the
/// request itself, rather than a quick, harmless failure.
///
/// Otherwise, when `mtls_required` is `true`, falls back to a bare TCP
/// connect on `port` if both app-layer probes fail — needed for
/// `tls.clientAuth.optional: false` sites, where this probe (no client
/// cert) is correctly rejected at the TLS layer before any HTTP response
/// exists, but the listener is nonetheless fully up. This fallback is
/// deliberately NOT applied to every config: a bare TCP connect only
/// proves the socket is listening, not that the HTTP/TLS/health-check path
/// actually works, so applying it universally would risk masking a
/// genuinely broken server as "ready" for any other test. Scoping it to
/// the cases that actually need it (`requires_mtls`/`requires_raw_tcp`)
/// keeps that guarantee intact everywhere else — see `mtls_required_*` in
/// `tests/mtls.rs` for the scenario the mTLS case unblocks.
fn probe_proxy(
    http: &str,
    https: &str,
    insecure: &reqwest::blocking::Client,
    port: u16,
    mtls_required: bool,
    raw_tcp: bool,
) -> bool {
    let bare_connect = || {
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_millis(200),
        )
        .is_ok()
    };
    if raw_tcp {
        return bare_connect();
    }
    let http_ok = local_client()
        .get(http)
        .send()
        .map(is_ready_status)
        .unwrap_or(false);
    let https_ok = insecure
        .get(https)
        .send()
        .map(is_ready_status)
        .unwrap_or(false);
    http_ok || https_ok || (mtls_required && bare_connect())
}

/// Detects whether `config` has any site with `tls.clientAuth.optional`
/// explicitly `false` (mTLS required) — the one case where a bare TCP
/// connect is accepted as a proxy-readiness signal in [`probe_proxy`].
/// `clientAuth.optional` defaults to `false` when `clientAuth` is present at
/// all but the field is omitted, matching `TlsClientAuth`'s own
/// `#[serde(default)]` in `src/config/schema/tls.rs`.
fn requires_mtls(config: &serde_json::Value) -> bool {
    let sites = match config.get("sites").and_then(|s| s.as_array()) {
        Some(sites) => sites.as_slice(),
        None => std::slice::from_ref(config), // single-site shorthand form
    };
    sites.iter().any(|site| {
        site.pointer("/tls/clientAuth").is_some_and(|ca| {
            !ca.get("optional")
                .and_then(|o| o.as_bool())
                .unwrap_or(false)
        })
    })
}

/// Detects whether the site bound to `port` has `tcp` set — a raw-TCP-proxy
/// site (`sites[].tcp`) speaks no HTTP at all on its port, so `probe_proxy`'s
/// HTTP/HTTPS health check can never succeed there; a bare TCP connect is
/// the only readiness signal available, same rationale as [`requires_mtls`].
///
/// Matched by `port`, not "any site has `tcp`" — a mixed multi-site config
/// (an HTTP site on the probed port, a `tcp:` site on another) must not let
/// the *other* site's raw-TCP-ness waive the HTTP health check on this one.
fn requires_raw_tcp(config: &serde_json::Value, port: u16) -> bool {
    let sites = match config.get("sites").and_then(|s| s.as_array()) {
        Some(sites) => sites.as_slice(),
        None => std::slice::from_ref(config), // single-site shorthand form
    };
    sites.iter().any(|site| {
        if site.get("tcp").is_none() {
            return false;
        }
        match site.get("port") {
            // a number: the site's one port
            Some(p) if p.is_u64() => p.as_u64() == Some(u64::from(port)),
            // a range ("5000-5010"): the site listens on every port inside it; a single port as a string ("9300"):
            // the site's one port (SitePort reads both)
            Some(p) if p.is_string() => p.as_str().is_some_and(|text| match text.split_once('-') {
                Some((first, last)) => {
                    let (first, last) = (first.trim().parse::<u16>(), last.trim().parse::<u16>());
                    match (first, last) {
                        (Ok(first), Ok(last)) => (first..=last).contains(&port),
                        _ => false,
                    }
                }
                None => text.trim().parse::<u16>() == Ok(port),
            }),
            _ => false,
        }
    })
}

/// Detects whether `config` has any site with `udp` on this exact port —
/// the case where the proxy has no readiness probe at all (see
/// [`TestServer::wait_ready`]'s doc comment for why the admin endpoint
/// stands in for it).
fn requires_raw_udp(config: &serde_json::Value, port: u16) -> bool {
    let sites = match config.get("sites").and_then(|s| s.as_array()) {
        Some(sites) => sites.as_slice(),
        None => std::slice::from_ref(config), // single-site shorthand form
    };
    sites.iter().any(|site| {
        if site.get("udp").is_none() {
            return false;
        }
        match site.get("port") {
            Some(p) if p.is_u64() => p.as_u64() == Some(u64::from(port)),
            // a range ("5000-5010"): the site listens on every port inside it; a single port as a
            // string ("9300"): the site's one port (SitePort reads both)
            Some(p) if p.is_string() => p.as_str().is_some_and(|text| match text.split_once('-') {
                Some((first, last)) => {
                    let (first, last) = (first.trim().parse::<u16>(), last.trim().parse::<u16>());
                    match (first, last) {
                        (Ok(first), Ok(last)) => (first..=last).contains(&port),
                        _ => false,
                    }
                }
                None => text.trim().parse::<u16>() == Ok(port),
            }),
            _ => false,
        }
    })
}

/// Poll the admin `/status` endpoint once.  Returns `true` on a 2xx response.
fn probe_admin(url: &str) -> bool {
    // Accept both 200 (no auth) and 401 (auth required) as "admin is ready".
    // 401 means the admin server is up and responding, it just requires a token.
    local_client()
        .get(url)
        .send()
        .map(|r| r.status().is_success() || r.status().as_u16() == 401)
        .unwrap_or(false)
}

/// A blocking client for the servers of the tests, which are all on the loopback. It never uses a proxy from the
/// environment (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`): a probe that went to a proxy could not tell that the server
/// is up, and every test would fail with "server did not become ready" (issue #709).
pub fn local_client() -> reqwest::blocking::Client {
    local_client_builder().build().expect("local client")
}

/// [`local_client`] before it is built, for a test that sets more on it (a timeout, redirects, a certificate).
pub fn local_client_builder() -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder().no_proxy()
}

/// `GET url` with [`local_client`]: what `reqwest::blocking::get` does, without reading a proxy from the environment.
pub fn get(url: impl reqwest::IntoUrl) -> reqwest::Result<reqwest::blocking::Response> {
    local_client().get(url).send()
}

/// Start a minimal HTTP echo server on an OS-assigned free port.
///
/// Responds to every request with a JSON body:
/// ```json
/// { "method": "GET", "path": "/...", "headers": { "x-foo": "bar", ... } }
/// ```
/// Binds to port 0 itself (rather than taking a pre-selected port from
/// [`free_port`]) so there's no TOCTOU gap between choosing a port and
/// actually binding it — the exact race `free_port`'s own doc comment
/// describes, which still occurs *across* test binaries since each binary's
/// atomic counter independently cycles the same 10000-19999 range.
///
/// Returns the bound port and a [`std::thread::JoinHandle`] for the server
/// thread. The thread loops on `listener.incoming()` with no shutdown
/// signal, so dropping the handle only detaches it — the thread and its
/// listening socket stay alive until the test process itself exits, not
/// until the handle drops. That's fine here: each test binary is short-lived
/// and the port is only ever reused by later test *processes*, never by
/// this same one.
pub fn start_echo_upstream() -> (u16, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("echo bind");
    let port = listener.local_addr().expect("echo local_addr").port();
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            // Read the HTTP request up to the blank line that ends its headers. One `read` returns whatever
            // has arrived so far, which can be less than the whole header block when the proxy writes it in
            // more than one piece, and the echo then reports a header the proxy did send as missing.
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut buf = vec![0u8; 16 * 1024];
            let mut n = 0;
            while n < buf.len() && !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf[n..]) {
                    Ok(0) | Err(_) => break,
                    Ok(m) => n += m,
                }
            }
            let raw = String::from_utf8_lossy(&buf[..n]);

            // Parse method, path, and headers from the raw HTTP/1.1 request.
            let mut lines = raw.lines();
            let first = lines.next().unwrap_or("");
            let mut parts = first.split_whitespace();
            let method = parts.next().unwrap_or("GET").to_owned();
            let path = parts.next().unwrap_or("/").to_owned();

            let mut headers = serde_json::Map::new();
            for line in &mut lines {
                if line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(": ") {
                    headers.insert(
                        k.to_ascii_lowercase(),
                        serde_json::Value::String(v.to_owned()),
                    );
                }
            }

            let body = serde_json::json!({ "method": method, "path": path, "headers": headers });
            let body_str = body.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_str.len(),
                body_str
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (port, handle)
}

/// Return a free TCP port on 127.0.0.1.
///
/// Uses ports in the range 10000–19999, which is below the Linux/macOS OS
/// ephemeral port range (32768+).  Picking from the ephemeral range meant
/// that the OS could assign the same port to an outgoing connection in the
/// narrow window between `free_port()` releasing the socket and the Conduit
/// server binding it, causing flaky "Address already in use" failures.
///
/// An atomic counter gives each call within the same process a different
/// starting point, further reducing intra-binary conflicts. The counter is
/// seeded from the process id, so the ~40 test binaries of one `cargo test`
/// run do not all start at 10000 and hand the same first ports to servers
/// whose predecessor in the previous binary may still be closing its
/// listener (Windows then reports `BindError 10013`, #477).
pub fn free_port() -> u16 {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;
    static NEXT: OnceLock<AtomicUsize> = OnceLock::new();
    let next = NEXT.get_or_init(|| AtomicUsize::new(std::process::id() as usize * 97));
    loop {
        // Wrap monotonically within 10000–19999.
        let p = (next.fetch_add(1, Ordering::Relaxed) % 10000 + 10000) as u16;
        // The servers under test bind `0.0.0.0`, so that is the address to probe: a port another process holds on the
        // wildcard address (or exclusively, or inside a reserved range on Windows) still lets a bind on 127.0.0.1
        // succeed, and the server then dies with `bind() failed ... os error 10013` (issue #677). Loopback is probed
        // too, for a listener that holds only that address.
        if TcpListener::bind(format!("0.0.0.0:{p}")).is_ok()
            && TcpListener::bind(format!("127.0.0.1:{p}")).is_ok()
        {
            return p;
        }
        // Port in use — skip it and try the next one.
    }
}

/// Generates a self-signed TLS certificate for `localhost` using `rcgen` and
/// writes `cert.pem` / `key.pem` into a temporary directory.
/// Returns the temp dir (kept alive for the test's duration) and the file paths.
pub fn make_self_signed_cert() -> (tempfile::TempDir, String, String) {
    use std::io::Write;

    use rcgen::{generate_simple_self_signed, CertifiedKey};

    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .expect("rcgen cert generation");

    let dir = tempfile::tempdir().expect("tempdir");

    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");

    std::fs::File::create(&cert_path)
        .expect("create cert.pem")
        .write_all(cert.pem().as_bytes())
        .expect("write cert.pem");

    std::fs::File::create(&key_path)
        .expect("create key.pem")
        .write_all(signing_key.serialize_pem().as_bytes())
        .expect("write key.pem");

    (
        dir,
        cert_path.to_string_lossy().into_owned(),
        key_path.to_string_lossy().into_owned(),
    )
}

// ── A CA and the client certificates it signs (mutual TLS) ────────────────────

/// Self-signed CA certificate and its `Issuer` handle, which signs client certificates.
pub fn new_ca() -> (rcgen::Certificate, rcgen::Issuer<'static, rcgen::KeyPair>) {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    };

    let mut params =
        CertificateParams::new(Vec::default()).expect("empty SAN can't produce an error");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, "conduit test CA");
    params.key_usages.push(KeyUsagePurpose::KeyCertSign);
    params.key_usages.push(KeyUsagePurpose::CrlSign);

    let key_pair = KeyPair::generate().expect("CA keypair");
    let cert = params.clone().self_signed(&key_pair).expect("self-sign CA");
    (cert, Issuer::new(params, key_pair))
}

/// A client leaf certificate signed by `issuer`, with the `ClientAuth` extended key usage mutual TLS needs.
pub fn new_client_cert(
    issuer: &rcgen::Issuer<'static, rcgen::KeyPair>,
) -> (rcgen::Certificate, rcgen::KeyPair) {
    use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose};

    let mut params =
        CertificateParams::new(Vec::default()).expect("empty SAN can't produce an error");
    params
        .distinguished_name
        .push(DnType::CommonName, "conduit test client");
    params.key_usages.push(KeyUsagePurpose::DigitalSignature);
    params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ClientAuth);

    let key_pair = KeyPair::generate().expect("client keypair");
    let cert = params
        .signed_by(&key_pair, issuer)
        .expect("sign client cert");
    (cert, key_pair)
}

/// Writes a CA certificate into `dir` as `ca.pem` and returns its path.
pub fn write_ca_pem(dir: &tempfile::TempDir, ca_cert: &rcgen::Certificate) -> String {
    use std::io::Write;

    let path = dir.path().join("ca.pem");
    std::fs::File::create(&path)
        .expect("create ca.pem")
        .write_all(ca_cert.pem().as_bytes())
        .expect("write ca.pem");
    path.to_string_lossy().into_owned()
}
