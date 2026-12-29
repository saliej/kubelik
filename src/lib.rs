//! Konex core library.
//!
//! The library exposes the configuration and CLI layers used by the `knx`
//! binary. Control-plane, agent, and networking modules will be added as the
//! implementation phases land.

pub mod cli;
pub mod config;

/// The Konex package version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
