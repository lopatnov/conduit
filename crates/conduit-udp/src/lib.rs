//! UDP datagram proxy crate for conduit's feature-driven Cargo workspace
//! (issue [#757](https://github.com/lopatnov/conduit/issues/757), item 5).
//!
//! ## Scope
//!
//! Owns [`UdpConfig`] (the `sites[].udp` config struct) and the real
//! `proxy::UdpProxyService` — a Pingora `BackgroundService` that relays
//! datagrams between a client port and a chosen upstream address.
//! `UdpConfig` is compiled into **every** conduit build — like
//! `TcpConfig`/`UploadConfig` — because `SiteConfig.udp` is not itself
//! feature-gated (a config file that sets `udp` without `--features udp`
//! must still parse cleanly and get an explicit `feature_warnings()`
//! warning, not a silent-drop or a hard parse error). Only the real
//! proxy is gated behind this crate's own `udp` Cargo feature; the root
//! crate's `udp` feature forwards into it via `lopatnov-conduit-udp/udp`.
//! The `dtls` feature (DTLS termination, `sites[].udp.dtls`) rides on
//! OpenSSL because rustls has no DTLS.
//!
//! `UdpProxyService` implements Pingora's own `BackgroundService` trait
//! directly — not a `conduit-core` chain trait (`RequestFilter`/
//! `ResponseFilter`/`LocalHandlerImpl`) — because Pingora 0.9 has no UDP
//! listener: datagram sockets cannot ride a `ListeningService`/`ServerApp`.
//! This is the same shape the upload server and the Admin API use. Per
//! `CONTRIBUTING.md`'s crate extraction recipe ("conduit-core dependency is
//! opt-in, not automatic"), this crate has no dependency on
//! `lopatnov-conduit-core` at all.

pub mod config;
pub mod target;
pub mod validate;
pub mod warnings;

#[cfg(feature = "udp")]
pub mod crypto;
#[cfg(feature = "dtls")]
pub mod dtls;
#[cfg(feature = "udp")]
pub mod proxy;
#[cfg(feature = "udp")]
pub mod proxy_protocol;
#[cfg(feature = "udp")]
pub mod ratelimit;
#[cfg(feature = "udp")]
pub mod relay;
#[cfg(feature = "udp")]
pub mod session;
#[cfg(feature = "udp")]
pub mod throttle;

pub use config::{DtlsConfig, PerIpRateLimit, UdpConfig};
