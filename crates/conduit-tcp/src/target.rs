//! How one `tcp.targets` entry is read: a host with its own port, or (on a port-range site) a host alone.
//!
//! The grammar is the one both passthrough transports share and lives in
//! [`conduit_config_core::target`]; the TCP proxy re-exports it under its historical name, so
//! `crate::target::Target` and every path through it keep resolving.

pub use conduit_config_core::target::{validate_targets, Target};
