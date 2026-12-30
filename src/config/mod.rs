//! JSON and YAML configuration loading, discovery, validation, and resolution.

mod error;
mod model;
mod resolve;

use std::collections::BTreeMap;

pub use error::ConfigError;
pub use model::{
    AddonsConfig, ApiConfig, AuditLog, Channel, ConfigOverrides, DatastoreConfig, EffectiveConfig,
    LogFormat, LogLevel, Mode, Profile, ResolvedConfig, SCHEMA_VERSION, Source, UpdatesConfig,
};
pub use resolve::{process_environment, resolve_config, unknown_environment_keys};

/// Environment values used during configuration resolution.
pub type EnvMap = BTreeMap<String, String>;

/// Directory name used for kubelik configuration and state under XDG base directories.
pub const CONFIG_DIR_NAME: &str = "kubelik";

/// Default configuration file name.
pub const CONFIG_FILE_NAME: &str = "config.json";

/// Names of the configuration file in a directory. At most one of them may exist.
pub const CONFIG_FILE_NAMES: [&str; 3] = [CONFIG_FILE_NAME, "config.yaml", "config.yml"];

/// Default state directory when running rootful.
pub const SYSTEM_DATA_DIR: &str = "/var/lib/kubelik";

/// Default API server port.
pub const DEFAULT_API_PORT: u16 = 6443;

/// Default datastore snapshot interval, in minutes.
pub const DEFAULT_DATASTORE_SNAPSHOT_INTERVAL_MINUTES: u32 = 60;

/// Default number of datastore snapshots retained.
pub const DEFAULT_DATASTORE_SNAPSHOT_RETENTION: u32 = 24;
