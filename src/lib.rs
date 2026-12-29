//! Konex core library.
//!
//! The library exposes the configuration, CLI, datastore, and certificate layers of the
//! `knx` binary. Control-plane, agent, and networking modules will be added as the
//! implementation phases land.

pub mod cli;
pub mod config;
pub mod datastore;
mod files;
pub mod kubeconfig;
pub mod pki;

/// The Konex package version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
