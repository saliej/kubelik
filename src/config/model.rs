use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;

use clap::ValueEnum;
use serde::de::value::MapAccessDeserializer;
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// Version of the JSON configuration schema.
pub const SCHEMA_VERSION: u32 = 1;

/// Built-in configuration profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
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
        parse_value_enum(value)
    }
}

/// Defaults contributed by a profile.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProfileDefaults {
    pub(crate) mode: Mode,
    pub(crate) log_level: LogLevel,
}

/// Execution mode for kubelik.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Rootless,
    Rootful,
}

impl FromStr for Mode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_value_enum(value)
    }
}

/// Logging verbosity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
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
        parse_value_enum(value)
    }
}

/// Which requests are in the audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum AuditLog {
    Off,
    /// Those that change something, and those that are not allowed
    Changes,
    /// Every request
    All,
}

impl FromStr for AuditLog {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_value_enum(value)
    }
}

/// The form of log messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Text,
    Json,
}

impl FromStr for LogFormat {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_value_enum(value)
    }
}

/// Parse a case-sensitive enum name, listing the accepted names on failure.
fn parse_value_enum<T: ValueEnum>(value: &str) -> Result<T, String> {
    <T as ValueEnum>::from_str(value, false).map_err(|_| {
        let names: Vec<_> = T::value_variants()
            .iter()
            .filter_map(ValueEnum::to_possible_value)
            .map(|name| name.get_name().to_owned())
            .collect();
        format!("expected one of: {}", names.join(", "))
    })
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
    pub log_format: LogFormat,
    pub audit_log: AuditLog,
    pub api: ApiConfig,
    pub datastore: DatastoreConfig,
    pub addons: AddonsConfig,
    pub updates: UpdatesConfig,
}

/// Which stability a user wants from new versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// Every release, also previews
    Edge,
    /// The latest release
    Stable,
    /// Releases that only get corrections for a longer time
    Lts,
}

impl FromStr for Channel {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_value_enum(value)
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Edge => "edge",
            Self::Stable => "stable",
            Self::Lts => "lts",
        })
    }
}

/// Where new versions come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatesConfig {
    /// A URL or a directory. Without it, nothing looks for new versions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub channel: Channel,
    /// The key that signs the releases of the source, instead of the one in the program.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    /// Install new versions without being asked.
    pub automatic: bool,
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

/// Parts of the cluster that can be replaced by others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddonsConfig {
    /// DNS for Services and Pods.
    pub dns: bool,
    /// An ingress controller at the ports 80 and 443.
    pub ingress: bool,
    /// Use this node for Services with the type `LoadBalancer`.
    pub load_balancer: bool,
    /// A default StorageClass with directories of the node.
    pub storage: bool,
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
    pub log_format: Option<LogFormat>,
    pub audit_log: Option<AuditLog>,
    pub api_bind_address: Option<IpAddr>,
    pub api_port: Option<u16>,
    pub snapshot_interval_minutes: Option<u32>,
    pub snapshot_retention: Option<u32>,
    pub addon_dns: Option<bool>,
    pub addon_ingress: Option<bool>,
    pub addon_load_balancer: Option<bool>,
    pub addon_storage: Option<bool>,
    pub update_source: Option<String>,
    pub update_channel: Option<Channel>,
    pub update_public_key: Option<String>,
    pub update_automatic: Option<bool>,
}

/// JSON configuration file contents. Every field is optional, but not nullable.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct ConfigFile {
    #[serde(deserialize_with = "some")]
    pub(crate) schema_version: Option<u32>,
    #[serde(deserialize_with = "some_name")]
    pub(crate) profile: Option<Profile>,
    #[serde(deserialize_with = "some_name")]
    pub(crate) mode: Option<Mode>,
    #[serde(deserialize_with = "some")]
    pub(crate) data_dir: Option<PathBuf>,
    #[serde(deserialize_with = "some_name")]
    pub(crate) log_level: Option<LogLevel>,
    #[serde(deserialize_with = "some_name")]
    pub(crate) log_format: Option<LogFormat>,
    #[serde(deserialize_with = "some_name")]
    pub(crate) audit_log: Option<AuditLog>,
    #[serde(deserialize_with = "some_object")]
    pub(crate) api: Option<ApiPatch>,
    #[serde(deserialize_with = "some_object")]
    pub(crate) datastore: Option<DatastorePatch>,
    #[serde(deserialize_with = "some_object")]
    pub(crate) addons: Option<AddonsPatch>,
    #[serde(deserialize_with = "some_object")]
    pub(crate) updates: Option<UpdatesPatch>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct UpdatesPatch {
    #[serde(deserialize_with = "some")]
    pub(crate) source: Option<String>,
    #[serde(deserialize_with = "some_name")]
    pub(crate) channel: Option<Channel>,
    #[serde(deserialize_with = "some")]
    pub(crate) public_key: Option<String>,
    #[serde(deserialize_with = "some")]
    pub(crate) automatic: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct ApiPatch {
    #[serde(deserialize_with = "some")]
    pub(crate) bind_address: Option<IpAddr>,
    #[serde(deserialize_with = "some")]
    pub(crate) port: Option<u16>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct DatastorePatch {
    #[serde(deserialize_with = "some")]
    pub(crate) snapshot_interval_minutes: Option<u32>,
    #[serde(deserialize_with = "some")]
    pub(crate) snapshot_retention: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct AddonsPatch {
    #[serde(deserialize_with = "some")]
    pub(crate) dns: Option<bool>,
    #[serde(deserialize_with = "some")]
    pub(crate) ingress: Option<bool>,
    #[serde(deserialize_with = "some")]
    pub(crate) load_balancer: Option<bool>,
    #[serde(deserialize_with = "some")]
    pub(crate) storage: Option<bool>,
}

/// Deserialize a field that may be omitted but not set to `null`.
fn some<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Deserialize an enum from its name only; derived implementations also accept objects.
fn some_name<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr<Err = String>,
{
    let name = String::deserialize(deserializer)?;
    name.parse()
        .map(Some)
        .map_err(|error| D::Error::custom(format!("invalid value {name:?}: {error}")))
}

fn some_object<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserialize_object(deserializer).map(Some)
}

/// Deserialize a struct from a JSON object only; derived implementations also accept arrays.
pub(crate) fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct ObjectVisitor<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectVisitor(PhantomData))
}
