//! The feature-off warning for `udp`, called by the root crate's `config::validate::feature_warnings()`.

use crate::config::UdpConfig;

/// `true` when this build has the `udp` feature. The root crate asserts at compile time that its own `udp`
/// feature agrees (`src/config/validate/warnings.rs`), so the two cannot drift apart unnoticed.
pub const COMPILED: bool = cfg!(feature = "udp");

/// `true` when this build has the `dtls` feature (which implies `udp`). The root crate asserts the same.
pub const DTLS_COMPILED: bool = cfg!(feature = "dtls");

/// The warning for `udp` that this build ignores because `udp` is not compiled in; `None` when the
/// feature is compiled in or `udp` is absent.
/// `i` is the site index used in the message.
pub fn feature_warning(i: usize, config: Option<&UdpConfig>) -> Option<String> {
    if COMPILED || config.is_none() {
        return None;
    }
    Some(feature_warning_text(i))
}

fn feature_warning_text(i: usize) -> String {
    format!(
        "sites[{i}].udp is configured but Conduit was compiled without the `udp` \
         feature — UDP proxy mode will be disabled. \
         Recompile with `--features udp` to enable."
    )
}

/// The warning for `udp.dtls` under a compiled-in `udp` feature whose build lacks the `dtls` feature;
/// `None` when `dtls` is compiled in, `udp` is missing (the block warning covers it), or `dtls` is absent.
pub fn dtls_warning(i: usize, config: Option<&UdpConfig>) -> Option<String> {
    if DTLS_COMPILED || !COMPILED {
        return None;
    }
    let dtls = config?.dtls.as_ref()?;
    let _ = dtls;
    Some(dtls_warning_text(i))
}

fn dtls_warning_text(i: usize) -> String {
    format!(
        "sites[{i}].udp.dtls is configured but Conduit was compiled without the `dtls` \
         feature — the site will not start (a DTLS port is never served in the clear). \
         Recompile with `--features udp-dtls` to enable."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DtlsConfig;

    fn udp_with_dtls() -> UdpConfig {
        UdpConfig {
            targets: vec!["dns:53".to_owned()],
            dtls: Some(DtlsConfig {
                cert: Some("cert.pem".to_owned()),
                key: Some("key.pem".to_owned()),
            }),
            ..UdpConfig::default()
        }
    }

    #[test]
    fn feature_warning_text_is_pinned() {
        assert_eq!(
            feature_warning_text(3),
            "sites[3].udp is configured but Conduit was compiled without the `udp` \
             feature — UDP proxy mode will be disabled. Recompile with `--features udp` \
             to enable."
        );
    }

    #[test]
    fn no_warning_when_not_configured() {
        assert_eq!(feature_warning(3, None), None);
    }

    #[test]
    fn warns_only_when_configured_and_not_compiled() {
        assert_eq!(
            feature_warning(3, Some(&UdpConfig::default())).is_some(),
            !COMPILED
        );
    }

    #[test]
    fn dtls_warning_text_is_pinned() {
        assert_eq!(
            dtls_warning_text(2),
            "sites[2].udp.dtls is configured but Conduit was compiled without the `dtls` \
             feature — the site will not start (a DTLS port is never served in the clear). \
             Recompile with `--features udp-dtls` to enable."
        );
    }

    #[test]
    fn dtls_warns_only_when_udp_is_compiled_and_dtls_is_not() {
        let cfg = udp_with_dtls();
        // With the whole feature off, the udp block warning stands in for this one.
        assert_eq!(
            dtls_warning(2, Some(&cfg)).is_some(),
            COMPILED && !DTLS_COMPILED
        );
        assert_eq!(dtls_warning(2, None), None);
        let plain = UdpConfig {
            targets: vec!["dns:53".to_owned()],
            ..UdpConfig::default()
        };
        assert_eq!(dtls_warning(2, Some(&plain)), None);
    }
}
