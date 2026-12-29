//! Konex core library.
//!
//! The library exposes the configuration, CLI, datastore, and certificate layers of the
//! `knx` binary. Control-plane, agent, and networking modules will be added as the
//! implementation phases land.

pub mod agent;
pub mod api;
pub mod cli;
pub mod config;
pub mod controllers;
pub mod datastore;
mod files;
pub mod kubeconfig;
pub mod pki;
pub mod server;

/// The Konex package version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The Kubernetes version whose API Konex implements (ADR 0004).
pub const KUBERNETES_VERSION: &str = "1.37.4";
