use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Version of the JSON configuration schema.
pub const SCHEMA_VERSION: u32 = 1;

/// Built-in configuration profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    Dev,
    Home,
    Edge,
}

impl Profile {
    pub(crate) fn defaults(self) -> ProfileDefaults {
        match self {
            Self::Dev => ProfileDefaults {
                mode: Mode::Rootless,
                log_level: LogLevel::Debug,
            },
            Self::Home => ProfileDefaults {
                mode: Mode::Rootless,
                log_level: LogLevel::Info,
            },
            Self::Edge => ProfileDefaults {
                mode: Mode::Rootful,
                log_level: LogLevel::Info,
            },
        }
    }
}

impl FromStr for Profile {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "dev" => Ok(Self::Dev),
            "home" => Ok(Self::Home),
            "edge" => Ok(Self::Edge),
            other => Err(format!(
                "invalid value {other:?} (expected one of: dev, home, edge)"
            )),
        }
    }
}

/// Defaults contributed by a profile.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProfileDefaults {
    pub(crate) mode: Mode,
    pub(crate) log_level: LogLevel,
}

/// Execution mode for Konex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Rootless,
    Rootful,
}

impl FromStr for Mode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "rootless" => Ok(Self::Rootless),
            "rootful" => Ok(Self::Rootful),
            other => Err(format!(
                "invalid value {other:?} (expected one of: rootless, rootful)"
            )),
        }
    }
}

/// Logging verbosity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl FromStr for LogLevel {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "error" => Ok(Self::Error),
            "warn" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            other => Err(format!(
                "invalid value {other:?} (expected one of: error, warn, info, debug, trace)"
            )),
        }
    }
}

/// Fully resolved configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveConfig {
    pub schema_version: u32,
    pub profile: Profile,
    pub mode: Mode,
    pub data_dir: PathBuf,
    pub log_level: LogLevel,
    pub api: ApiConfig,
    pub datastore: DatastoreConfig,
}

/// API server listener settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiConfig {
    pub bind_address: IpAddr,
    pub port: u16,
}

/// Datastore lifecycle settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatastoreConfig {
    pub snapshot_interval_minutes: u32,
    pub snapshot_retention: u32,
}

/// Where a resolved configuration value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Flag,
    Env,
    File,
    Profile,
    Builtin,
    Derived,
}

/// Resolved configuration with provenance information.
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub effective: EffectiveConfig,
    pub sources: BTreeMap<String, Source>,
    pub config_file: Option<PathBuf>,
}

/// Explicit overrides supplied on the command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigOverrides {
    pub config_path: Option<PathBuf>,
    pub profile: Option<Profile>,
    pub mode: Option<Mode>,
    pub data_dir: Option<PathBuf>,
    pub log_level: Option<LogLevel>,
    pub api_bind_address: Option<IpAddr>,
    pub api_port: Option<u16>,
    pub snapshot_interval_minutes: Option<u32>,
    pub snapshot_retention: Option<u32>,
}

/// JSON configuration file contents. Every field is optional.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ConfigFile {
    pub(crate) schema_version: Option<u32>,
    pub(crate) profile: Option<Profile>,
    pub(crate) mode: Option<Mode>,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) log_level: Option<LogLevel>,
    pub(crate) api: Option<ApiPatch>,
    pub(crate) datastore: Option<DatastorePatch>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ApiPatch {
    pub(crate) bind_address: Option<IpAddr>,
    pub(crate) port: Option<u16>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DatastorePatch {
    pub(crate) snapshot_interval_minutes: Option<u32>,
    pub(crate) snapshot_retention: Option<u32>,
}
