use std::sync::Arc;

use pingora_core::listeners::tls::TlsSettings;
// pingora-core re-exports pingora-rustls as `tls` when the rustls feature is enabled.
use pingora_core::tls::{ClientCertVerifier, RootCertStore, WebPkiClientVerifier};

use crate::config::schema::TlsClientAuth;

// ── SNI note ──────────────────────────────────────────────────────────────────
//
// Multi-certificate SNI (serving a different cert per hostname on the same port)
// is not currently supported by Conduit.  Every listener is built from a single
// cert/key pair (`TlsSettings::intermediate`), which Pingora turns into a
// single-certificate rustls `ServerConfig`.  (Pingora 0.8 explicitly disabled
// certificate callbacks for its rustls backend; 0.9 offers
// `TlsSettings::set_cert_resolver` for dynamic SNI-based selection, but Conduit
// does not install a resolver yet.)
//
// Consequence: when multiple HTTPS sites share a port, only the first
// `tls.cert` / `tls.key` pair registered for that port is used.  All sites on
// the port receive the same certificate regardless of the SNI hostname the
// client sends.
//
// Future path: register a `ResolvesServerCert` through
// `TlsSettings::set_cert_resolver` (Pingora 0.9+ rustls backend — the same hook
// that would allow a live certificate swap), or use Pingora's boringssl/openssl
// backend (build feature `openssl_derived`), which supports `TlsAcceptCallbacks`.

/// Build a Pingora [`TlsSettings`] from explicit certificate and key file paths.
///
/// Set `enable_h2` to `true` to negotiate HTTP/2 via ALPN (in addition to HTTP/1.1).
pub fn make_tls_settings(
    cert_path: &str,
    key_path: &str,
    enable_h2: bool,
) -> anyhow::Result<TlsSettings> {
    let mut settings = TlsSettings::intermediate(cert_path, key_path)
        .map_err(|e| anyhow::anyhow!("failed to load TLS certificate from {cert_path}: {e}"))?;
    // `intermediate` only stores the paths and Pingora reads the files later, in `build()`, which panics on a missing or
    // unparseable one. The setters read and check them now, so the error names the file and stops the start cleanly.
    settings
        .set_certificate_chain_file(cert_path)
        .map_err(|e| anyhow::anyhow!("failed to load TLS certificate from {cert_path}: {e}"))?;
    settings
        .set_private_key_file(key_path)
        .map_err(|e| anyhow::anyhow!("failed to load TLS private key from {key_path}: {e}"))?;
    // Each file is valid on its own at this point, but `build()` also unwraps rustls's check that the key belongs to the
    // certificate: a valid certificate with another valid key would still panic there. The admin API's check runs the same
    // rustls call, so a mismatched pair is refused here, naming both files.
    // The files are read as bytes and converted lossily, like Pingora's loader reads them: text outside the BEGIN/END
    // blocks (a Latin-1 comment, `openssl x509 -text` output) is ignored by the PEM parser and must not make a file that
    // starts today fail on UTF-8 here.
    let cert_pem = std::fs::read(cert_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .map_err(|e| anyhow::anyhow!("failed to read TLS certificate {cert_path}: {e}"))?;
    let key_pem = std::fs::read(key_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .map_err(|e| anyhow::anyhow!("failed to read TLS private key {key_path}: {e}"))?;
    validate_cert_key_pem(&cert_pem, &key_pem).map_err(|e| {
        anyhow::anyhow!(
            "TLS certificate {cert_path} and private key {key_path} cannot be used together: {e}"
        )
    })?;

    if enable_h2 {
        settings.enable_h2();
    }

    Ok(settings)
}

/// Validated TLS inputs that yield one [`TlsSettings`] per listener port of a range: the mTLS CA is loaded
/// once and shared across every port, and each port's certificate/key pair is checked (the first at
/// [`Self::new`], every later one re-read and re-validated in [`Self::next_settings`]), so a mismatched or
/// vanished pair is a named start-up error instead of rustls's own panic in `build()`.
pub struct PreparedTlsSettings<'a> {
    cert_path: &'a str,
    key_path: &'a str,
    enable_h2: bool,
    verifier: Option<Arc<dyn ClientCertVerifier>>,
    first: Option<TlsSettings>,
}

impl<'a> PreparedTlsSettings<'a> {
    /// Validate `cert_path` and `key_path` (and load the optional mTLS CA) once, logging
    /// mTLS enablement once, and hold the validated first [`TlsSettings`].
    pub fn new(
        cert_path: &'a str,
        key_path: &'a str,
        enable_h2: bool,
        client_auth: Option<&TlsClientAuth>,
    ) -> anyhow::Result<Self> {
        let mut settings = make_tls_settings(cert_path, key_path, enable_h2)?;
        let verifier = match client_auth {
            Some(ca) => {
                let v = build_client_verifier(&ca.ca, ca.optional)
                    .map_err(|e| anyhow::anyhow!("failed to load mTLS CA from {}: {e}", ca.ca))?;
                settings.set_client_cert_verifier(Arc::clone(&v));
                tracing::info!(
                    ca = %ca.ca,
                    optional = ca.optional,
                    "mTLS client certificate verification enabled"
                );
                Some(v)
            }
            None => None,
        };
        Ok(Self {
            cert_path,
            key_path,
            enable_h2,
            verifier,
            first: Some(settings),
        })
    }

    /// Return the prepared [`TlsSettings`] for the next listener port.
    pub fn next_settings(&mut self) -> anyhow::Result<TlsSettings> {
        if let Some(first) = self.first.take() {
            return Ok(first);
        }
        // Every port after the first runs the same checks the first one ran: the files are read and the pair
        // validated again, so a pair that does not match (or a file that vanished since the first port) is a
        // named start-up error here instead of rustls's own panic in `build()`.
        let mut settings = make_tls_settings(self.cert_path, self.key_path, self.enable_h2)?;
        if let Some(verifier) = &self.verifier {
            settings.set_client_cert_verifier(Arc::clone(verifier));
        }
        Ok(settings)
    }
}

/// Build a Pingora [`TlsSettings`] with mTLS client certificate verification.
///
/// Loads the CA certificate from `client_auth.ca` (PEM) and builds a
/// `WebPkiClientVerifier` that Pingora uses for every incoming TLS connection.
///
/// When `client_auth.optional` is `true`, client certificates are requested
/// but not required (equivalent to nginx `ssl_verify_client optional`).
pub fn make_tls_settings_with_client_auth(
    cert_path: &str,
    key_path: &str,
    enable_h2: bool,
    client_auth: &TlsClientAuth,
) -> anyhow::Result<TlsSettings> {
    PreparedTlsSettings::new(cert_path, key_path, enable_h2, Some(client_auth))?.next_settings()
}
/// Moved to `crates/conduit-admin` (issue #146) with the `POST /certs/reload` handler that uses it; re-exported so
/// this module's tests and callers keep the old path.
pub use conduit_admin::api::validate_cert_key_pem;

/// Load CA certificates from a PEM file and build a `WebPkiClientVerifier`.
fn build_client_verifier(
    ca_path: &str,
    optional: bool,
) -> anyhow::Result<Arc<dyn ClientCertVerifier>> {
    let mut root_store = RootCertStore::empty();

    // pingora_core::tls::load_ca_file_into_store loads all CA certs from a PEM file.
    pingora_core::tls::load_ca_file_into_store(ca_path, &mut root_store)
        .map_err(|e| anyhow::anyhow!("failed to load CA certs from {ca_path}: {e}"))?;

    if root_store.is_empty() {
        anyhow::bail!("no CA certificates found in {ca_path}");
    }

    let root_store = Arc::new(root_store);
    let verifier: Arc<dyn ClientCertVerifier> = if optional {
        // Request cert but do not require it (nginx ssl_verify_client optional).
        // `.allow_unauthenticated()` makes the certificate optional.
        WebPkiClientVerifier::builder(root_store)
            .allow_unauthenticated()
            .build()
            .map_err(|e| anyhow::anyhow!("build optional client verifier: {e}"))?
    } else {
        // Require a valid client certificate — reject the handshake otherwise.
        WebPkiClientVerifier::builder(root_store)
            .build()
            .map_err(|e| anyhow::anyhow!("build required client verifier: {e}"))?
    };

    Ok(verifier)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::validate_cert_key_pem;

    /// Generate a self-signed (cert PEM, key PEM) pair for testing.
    fn generate_self_signed() -> (String, String) {
        let key_pair = rcgen::KeyPair::generate().expect("keygen");
        let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .expect("params")
            .self_signed(&key_pair)
            .expect("self-signed cert");
        (cert.pem(), key_pair.serialize_pem())
    }

    /// Pingora's `TlsSettings::intermediate` only stores the paths and reads the files in `build()`, which panics: the
    /// settings must read them, so a missing or non-PEM file is an error that names the file.
    #[test]
    fn make_tls_settings_reports_a_missing_or_unreadable_file() {
        use super::make_tls_settings;
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = generate_self_signed();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(path("cert.pem"), cert).unwrap();
        std::fs::write(path("key.pem"), key).unwrap();
        std::fs::write(path("junk.pem"), "this is not PEM").unwrap();
        // A valid certificate with the valid key of another pair: each file is fine alone, the pair is not.
        std::fs::write(path("other-key.pem"), generate_self_signed().1).unwrap();
        assert!(make_tls_settings(&path("cert.pem"), &path("key.pem"), false).is_ok());

        // Bytes outside the PEM blocks are ignored by the parsers, even when they are not UTF-8 (a Latin-1 comment): such
        // a file starts today and must keep starting.
        let mut with_comment = b"# issued by caf\xe9 CA\n".to_vec();
        with_comment.extend(std::fs::read(path("cert.pem")).unwrap());
        std::fs::write(path("commented-cert.pem"), with_comment).unwrap();
        assert!(
            make_tls_settings(&path("commented-cert.pem"), &path("key.pem"), false).is_ok(),
            "a non-UTF-8 comment outside the PEM block must not stop the start"
        );

        for (cert_file, key_file, named) in [
            ("missing-cert.pem", "key.pem", "missing-cert.pem"),
            ("cert.pem", "missing-key.pem", "missing-key.pem"),
            ("junk.pem", "key.pem", "junk.pem"),
            ("cert.pem", "junk.pem", "junk.pem"),
            ("cert.pem", "other-key.pem", "other-key.pem"),
        ] {
            let err = make_tls_settings(&path(cert_file), &path(key_file), false)
                .err()
                .unwrap_or_else(|| panic!("{cert_file} + {key_file} must be refused"))
                .to_string();
            assert!(err.contains(named), "the error must name {named}: {err}");
        }
    }

    /// Every port of a range gets the first port's checks: a pair that stops matching between two ports of the
    /// same range is a named error, not rustls's panic in `build()`.
    #[test]
    fn prepared_tls_settings_revalidate_every_port() {
        use super::PreparedTlsSettings;
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = generate_self_signed();
        let cert_path = dir.path().join("cert.pem").to_str().unwrap().to_string();
        let key_path = dir.path().join("key.pem").to_str().unwrap().to_string();
        std::fs::write(&cert_path, cert).unwrap();
        std::fs::write(&key_path, key).unwrap();
        let mut prepared = PreparedTlsSettings::new(&cert_path, &key_path, false, None).unwrap();
        assert!(prepared.next_settings().is_ok());
        assert!(
            prepared.next_settings().is_ok(),
            "a second port of the same pair must build"
        );
        // The key of another pair: each file is valid alone, the pair is not — refused with the same named
        // error the first port gets.
        std::fs::write(&key_path, generate_self_signed().1).unwrap();
        let err = prepared
            .next_settings()
            .err()
            .expect("a mismatched pair must be refused");
        assert!(
            err.to_string().contains("cannot be used together"),
            "the error must name the mismatch: {err}"
        );
    }

    #[test]
    fn valid_self_signed_pair_passes() {
        let (cert, key) = generate_self_signed();
        assert!(
            validate_cert_key_pem(&cert, &key).is_ok(),
            "valid self-signed pair must pass validation"
        );
    }

    #[test]
    fn mismatched_key_is_rejected() {
        let (cert, _) = generate_self_signed();
        let (_, other_key) = generate_self_signed();
        let result = validate_cert_key_pem(&cert, &other_key);
        assert!(result.is_err(), "mismatched key must be rejected");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("cert/key validation failed"),
            "error should mention validation: {msg}"
        );
    }

    #[test]
    fn empty_cert_pem_is_rejected() {
        let (_, key) = generate_self_signed();
        let result = validate_cert_key_pem("", &key);
        assert!(result.is_err(), "empty cert PEM must be rejected");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("no X.509 certificates"),);
    }

    #[test]
    fn empty_key_pem_is_rejected() {
        let (cert, _) = generate_self_signed();
        let result = validate_cert_key_pem(&cert, "");
        assert!(result.is_err(), "empty key PEM must be rejected");
        assert!(result.unwrap_err().to_string().contains("no private key"),);
    }

    #[test]
    fn garbage_pem_is_rejected() {
        let result = validate_cert_key_pem("not a cert", "not a key");
        assert!(result.is_err(), "garbage input must be rejected");
    }

    #[test]
    fn cert_with_non_cert_pem_item_is_rejected() {
        // A key PEM passed where the cert PEM is expected.
        let (_, key) = generate_self_signed();
        // Pass the key PEM as the cert PEM → no X.509 certificate found.
        let result = validate_cert_key_pem(&key, &key);
        assert!(result.is_err(), "key-as-cert must be rejected");
    }

    #[test]
    fn valid_pair_accepted_twice() {
        // Calling validate twice on the same pair must both succeed
        // (no global state mutation that would break the second call).
        let (cert, key) = generate_self_signed();
        assert!(validate_cert_key_pem(&cert, &key).is_ok());
        assert!(validate_cert_key_pem(&cert, &key).is_ok());
    }

    #[test]
    fn two_different_valid_pairs_both_accepted() {
        let (cert1, key1) = generate_self_signed();
        let (cert2, key2) = generate_self_signed();
        assert!(validate_cert_key_pem(&cert1, &key1).is_ok());
        assert!(validate_cert_key_pem(&cert2, &key2).is_ok());
    }

    #[test]
    fn cert_with_extra_whitespace_accepted() {
        let (cert, key) = generate_self_signed();
        let cert_with_ws = format!("\n{cert}\n");
        // Rustls should tolerate leading/trailing whitespace in PEM input.
        assert!(
            validate_cert_key_pem(&cert_with_ws, &key).is_ok(),
            "cert with surrounding whitespace must be accepted"
        );
    }

    // ── build_client_verifier ─────────────────────────────────────────────────

    /// Ensure the rustls crypto provider is installed before any test that
    /// uses WebPkiClientVerifier.  `validate_cert_key_pem` does this too, but
    /// when tests run in parallel the order is non-deterministic; calling here
    /// guarantees the provider is ready regardless of execution order.
    fn ensure_crypto_provider() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    #[test]
    fn build_client_verifier_with_valid_ca_required() {
        use super::build_client_verifier;
        ensure_crypto_provider();
        // Generate a self-signed cert to use as CA.
        let key_pair = rcgen::KeyPair::generate().expect("keygen");
        let cert = rcgen::CertificateParams::new(vec!["ca.example.com".to_string()])
            .expect("params")
            .self_signed(&key_pair)
            .expect("cert");
        let cert_pem = cert.pem();

        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, &cert_pem).unwrap();

        // Required (not optional) client auth.
        let result = build_client_verifier(ca_path.to_str().unwrap(), false);
        assert!(result.is_ok(), "valid CA must build verifier: {result:?}");
    }

    #[test]
    fn build_client_verifier_with_valid_ca_optional() {
        use super::build_client_verifier;
        ensure_crypto_provider();
        let key_pair = rcgen::KeyPair::generate().expect("keygen");
        let cert = rcgen::CertificateParams::new(vec!["ca.example.com".to_string()])
            .expect("params")
            .self_signed(&key_pair)
            .expect("cert");
        let cert_pem = cert.pem();

        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, &cert_pem).unwrap();

        // Optional client auth.
        let result = build_client_verifier(ca_path.to_str().unwrap(), true);
        assert!(
            result.is_ok(),
            "optional CA must build verifier: {result:?}"
        );
    }

    #[test]
    fn build_client_verifier_missing_file_returns_error() {
        use super::build_client_verifier;
        ensure_crypto_provider();
        let result = build_client_verifier("/nonexistent/ca.pem", false);
        assert!(result.is_err(), "missing CA file must return error");
    }

    #[test]
    fn build_client_verifier_empty_pem_returns_error() {
        use super::build_client_verifier;
        ensure_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("empty.pem");
        std::fs::write(&ca_path, "").unwrap();
        let result = build_client_verifier(ca_path.to_str().unwrap(), false);
        assert!(result.is_err(), "empty CA file must return error");
    }
}
