//! A counter that says when a repeated event is worth a log line — the shared implementation lives in
//! `conduit-config-core` ([`conduit_config_core::throttle`]), where both passthrough crates read it from:
//! the TCP and UDP proxies produce the same shape of client-driven log noise, so the throttle is one
//! struct, not two copies.

pub use conduit_config_core::throttle::Throttle;
