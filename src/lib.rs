//! Konex core library.
//!
//! The library contains everything that the `knx` binary does: configuration, CLI, datastore, API
//! server, controllers, and the node agent.

mod addons;
pub mod agent;
pub mod api;
mod audit;
pub mod auth;
mod backup;
mod cel;
pub mod cli;
mod client;
pub mod config;
mod container;
pub mod controllers;
pub mod datastore;
mod debug;
mod doctor;
mod files;
#[cfg(test)]
mod fuzz;
pub mod kubeconfig;
pub mod pki;
pub mod server;
pub mod telemetry;
mod tree;
pub mod upgrade;
pub mod usage;
mod yaml;

/// The version of Konex. Tests of upgrades build other ones.
pub const VERSION: &str = match option_env!("KONEX_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// The Kubernetes version whose API Konex implements (ADR 0004).
pub const KUBERNETES_VERSION: &str = "1.37.4";

/// The architecture in the notation of Kubernetes.
pub(crate) fn architecture() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}
