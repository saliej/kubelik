//! Konex core library.
//!
//! The library exposes the configuration, CLI, and datastore layers used by the `knx`
//! binary. Control-plane, agent, and networking modules will be added as the
//! implementation phases land.

pub mod cli;
pub mod config;
pub mod datastore;

/// The Konex package version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
