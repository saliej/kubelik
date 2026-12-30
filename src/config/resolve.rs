use std::collections::BTreeMap;
use std::env::VarError;
use std::fmt::Display;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::error::ConfigError;
use super::model::{
    AddonsConfig, ApiConfig, AuditLog, Channel, ConfigFile, ConfigOverrides, DatastoreConfig,
    EffectiveConfig, LogFormat, LogLevel, Mode, Profile, ResolvedConfig, Source, UpdatesConfig,
    deserialize_object,
};
use super::{
    CONFIG_DIR_NAME, CONFIG_FILE_NAME, CONFIG_FILE_NAMES, DEFAULT_API_PORT,
    DEFAULT_DATASTORE_SNAPSHOT_INTERVAL_MINUTES, DEFAULT_DATASTORE_SNAPSHOT_RETENTION, EnvMap,
    SCHEMA_VERSION, SYSTEM_DATA_DIR,
};

const ENV_KEYS: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "KBK_ADDON_DNS",
    "KBK_ADDON_INGRESS",
    "KBK_ADDON_LOAD_BALANCER",
    "KBK_ADDON_STORAGE",
    "KBK_API_BIND",
    "KBK_API_PORT",
    "KBK_AUDIT_LOG",
    "KBK_CONFIG",
    "KBK_DATA_DIR",
    "KBK_LOG_FORMAT",
    "KBK_LOG_LEVEL",
    "KBK_MODE",
    "KBK_PROFILE",
    "KBK_SNAPSHOT_INTERVAL_MINUTES",
    "KBK_SNAPSHOT_RETENTION",
    "KBK_UPDATE_AUTOMATIC",
    "KBK_UPDATE_CHANNEL",
    "KBK_UPDATE_PUBLIC_KEY",
    "KBK_UPDATE_SOURCE",
];

/// Capture the supported process environment without touching unrelated variables.
pub fn process_environment() -> Result<EnvMap, ConfigError> {
    let mut environment = BTreeMap::new();
    for &key in ENV_KEYS {
        match std::env::var(key) {
            Ok(value) => {
                environment.insert(key.to_owned(), value);
            }
            Err(VarError::NotPresent) => {}
            Err(VarError::NotUnicode(_)) => {
                return Err(ConfigError::Env {
                    key,
                    message: "value is not valid UTF-8".to_owned(),
                });
            }
        }
    }
    Ok(environment)
}

/// Names of `KBK_*` variables in the process environment that kubelik does not recognize.
pub fn unknown_environment_keys() -> Vec<String> {
    let mut keys: Vec<_> = std::env::vars_os()
        .map(|(key, _)| key.to_string_lossy().into_owned())
        .filter(|key| key.starts_with("KBK_") && !ENV_KEYS.contains(&key.as_str()))
        .collect();
    keys.sort();
    keys
}

/// Resolve configuration from flags, environment, file, profile defaults, and built-ins.
pub fn resolve_config(
    overrides: &ConfigOverrides,
    env: &EnvMap,
) -> Result<ResolvedConfig, ConfigError> {
    let config_file = discover_config_file(overrides, env)?;
    let file = match &config_file {
        Some(path) => load_config_file(path)?,
        None => ConfigFile::default(),
    };
    let ConfigFile {
        schema_version: file_schema_version,
        profile: file_profile,
        mode: file_mode,
        data_dir: file_data_dir,
        log_level: file_log_level,
        log_format: file_log_format,
        audit_log: file_audit_log,
        api: file_api,
        datastore: file_datastore,
        addons: file_addons,
        updates: file_updates,
    } = file;
    let api = file_api.unwrap_or_default();
    let datastore = file_datastore.unwrap_or_default();
    let addons = file_addons.unwrap_or_default();
    let updates = file_updates.unwrap_or_default();

    let (schema_version, schema_source) = match file_schema_version {
        Some(version) => (version, Source::File),
        None => (SCHEMA_VERSION, Source::Builtin),
    };

    let (profile, profile_source) = select(
        overrides.profile,
        parse_env::<Profile>(env, "KBK_PROFILE")?,
        file_profile,
        Profile::Home,
        Source::Builtin,
    );
    let defaults = profile.defaults();
    let (mode, mode_source) = select(
        overrides.mode,
        parse_env::<Mode>(env, "KBK_MODE")?,
        file_mode,
        defaults.mode,
        Source::Profile,
    );
    let (log_level, log_level_source) = select(
        overrides.log_level,
        parse_env::<LogLevel>(env, "KBK_LOG_LEVEL")?,
        file_log_level,
        defaults.log_level,
        Source::Profile,
    );
    let (log_format, log_format_source) = select(
        overrides.log_format,
        parse_env::<LogFormat>(env, "KBK_LOG_FORMAT")?,
        file_log_format,
        LogFormat::Text,
        Source::Builtin,
    );
    let (audit_log, audit_log_source) = select(
        overrides.audit_log,
        parse_env::<AuditLog>(env, "KBK_AUDIT_LOG")?,
        file_audit_log,
        AuditLog::Off,
        Source::Builtin,
    );
    let (bind_address, bind_source) = select(
        overrides.api_bind_address,
        parse_env::<IpAddr>(env, "KBK_API_BIND")?,
        api.bind_address,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        Source::Builtin,
    );
    let (port, port_source) = select(
        overrides.api_port,
        parse_env::<u16>(env, "KBK_API_PORT")?,
        api.port,
        DEFAULT_API_PORT,
        Source::Builtin,
    );
    let (snapshot_interval_minutes, snapshot_interval_source) = select(
        overrides.snapshot_interval_minutes,
        parse_env::<u32>(env, "KBK_SNAPSHOT_INTERVAL_MINUTES")?,
        datastore.snapshot_interval_minutes,
        DEFAULT_DATASTORE_SNAPSHOT_INTERVAL_MINUTES,
        Source::Builtin,
    );
    let (snapshot_retention, snapshot_retention_source) = select(
        overrides.snapshot_retention,
        parse_env::<u32>(env, "KBK_SNAPSHOT_RETENTION")?,
        datastore.snapshot_retention,
        DEFAULT_DATASTORE_SNAPSHOT_RETENTION,
        Source::Builtin,
    );

    let (dns, dns_source) = select(
        overrides.addon_dns,
        parse_env::<bool>(env, "KBK_ADDON_DNS")?,
        addons.dns,
        true,
        Source::Builtin,
    );
    let (ingress, ingress_source) = select(
        overrides.addon_ingress,
        parse_env::<bool>(env, "KBK_ADDON_INGRESS")?,
        addons.ingress,
        true,
        Source::Builtin,
    );
    let (load_balancer, load_balancer_source) = select(
        overrides.addon_load_balancer,
        parse_env::<bool>(env, "KBK_ADDON_LOAD_BALANCER")?,
        addons.load_balancer,
        true,
        Source::Builtin,
    );

    let (storage, storage_source) = select(
        overrides.addon_storage,
        parse_env::<bool>(env, "KBK_ADDON_STORAGE")?,
        addons.storage,
        true,
        Source::Builtin,
    );

    let (update_source, update_source_source) = select(
        overrides.update_source.clone().map(Some),
        env.get("KBK_UPDATE_SOURCE").cloned().map(Some),
        updates.source.map(Some),
        None,
        Source::Builtin,
    );
    let (channel, channel_source) = select(
        overrides.update_channel,
        parse_env::<Channel>(env, "KBK_UPDATE_CHANNEL")?,
        updates.channel,
        Channel::Stable,
        Source::Builtin,
    );
    let (public_key, public_key_source) = select(
        overrides.update_public_key.clone().map(Some),
        env.get("KBK_UPDATE_PUBLIC_KEY").cloned().map(Some),
        updates.public_key.map(Some),
        None,
        Source::Builtin,
    );
    let (automatic, automatic_source) = select(
        overrides.update_automatic,
        parse_env::<bool>(env, "KBK_UPDATE_AUTOMATIC")?,
        updates.automatic,
        false,
        Source::Builtin,
    );
    let updates = UpdatesConfig {
        source: update_source.filter(|source| !source.is_empty()),
        channel,
        public_key: public_key.filter(|key| !key.is_empty()),
        automatic,
    };

    let (data_dir, data_dir_source) = if let Some(path) = &overrides.data_dir {
        (path.clone(), Source::Flag)
    } else if let Some(path) = env.get("KBK_DATA_DIR") {
        if path.is_empty() {
            return Err(ConfigError::Env {
                key: "KBK_DATA_DIR",
                message: "must not be empty".to_owned(),
            });
        }
        (PathBuf::from(path.as_str()), Source::Env)
    } else if let Some(path) = file_data_dir {
        (path, Source::File)
    } else {
        (derive_data_dir(mode, env)?, Source::Derived)
    };

    validate(
        &schema_version,
        &data_dir,
        port,
        snapshot_interval_minutes,
        snapshot_retention,
        &updates,
    )?;

    let mut sources = BTreeMap::new();
    sources.insert("schemaVersion".to_owned(), schema_source);
    sources.insert("profile".to_owned(), profile_source);
    sources.insert("mode".to_owned(), mode_source);
    sources.insert("dataDir".to_owned(), data_dir_source);
    sources.insert("logLevel".to_owned(), log_level_source);
    sources.insert("logFormat".to_owned(), log_format_source);
    sources.insert("auditLog".to_owned(), audit_log_source);
    sources.insert("api.bindAddress".to_owned(), bind_source);
    sources.insert("api.port".to_owned(), port_source);
    sources.insert(
        "datastore.snapshotIntervalMinutes".to_owned(),
        snapshot_interval_source,
    );
    sources.insert(
        "datastore.snapshotRetention".to_owned(),
        snapshot_retention_source,
    );
    sources.insert("addons.dns".to_owned(), dns_source);
    sources.insert("addons.ingress".to_owned(), ingress_source);
    sources.insert("addons.loadBalancer".to_owned(), load_balancer_source);
    sources.insert("addons.storage".to_owned(), storage_source);
    for (key, is_set, source) in [
        ("source", updates.source.is_some(), update_source_source),
        ("channel", true, channel_source),
        ("publicKey", updates.public_key.is_some(), public_key_source),
        ("automatic", true, automatic_source),
    ] {
        if is_set {
            sources.insert(format!("updates.{key}"), source);
        }
    }

    let effective = EffectiveConfig {
        schema_version,
        profile,
        mode,
        data_dir,
        log_level,
        log_format,
        audit_log,
        api: ApiConfig { bind_address, port },
        datastore: DatastoreConfig {
            snapshot_interval_minutes,
            snapshot_retention,
        },
        addons: AddonsConfig {
            dns,
            ingress,
            load_balancer,
            storage,
        },
        updates,
    };

    Ok(ResolvedConfig {
        effective,
        sources,
        config_file,
    })
}

fn select<T>(
    flag: Option<T>,
    env: Option<T>,
    file: Option<T>,
    fallback: T,
    fallback_source: Source,
) -> (T, Source) {
    if let Some(value) = flag {
        return (value, Source::Flag);
    }
    if let Some(value) = env {
        return (value, Source::Env);
    }
    if let Some(value) = file {
        return (value, Source::File);
    }
    (fallback, fallback_source)
}

fn parse_env<T>(env: &EnvMap, key: &'static str) -> Result<Option<T>, ConfigError>
where
    T: FromStr,
    T::Err: Display,
{
    env.get(key)
        .map(|raw| {
            raw.parse::<T>().map_err(|error| ConfigError::Env {
                key,
                message: format!("invalid value {raw:?}: {error}"),
            })
        })
        .transpose()
}

fn discover_config_file(
    overrides: &ConfigOverrides,
    env: &EnvMap,
) -> Result<Option<PathBuf>, ConfigError> {
    let explicit = match (&overrides.config_path, env.get("KBK_CONFIG")) {
        (Some(path), _) => Some(path.clone()),
        (None, Some(raw)) if raw.is_empty() => {
            return Err(ConfigError::Env {
                key: "KBK_CONFIG",
                message: "must not be empty".to_owned(),
            });
        }
        (None, Some(raw)) => Some(PathBuf::from(raw.as_str())),
        (None, None) => None,
    };
    if let Some(path) = explicit {
        // A directory stands for the configuration file in it, which must exist.
        if !path.is_dir() {
            return Ok(Some(path));
        }
        return match file_in(&path)? {
            Some(file) => Ok(Some(file)),
            None => Err(ConfigError::Read {
                source: io::Error::new(
                    ErrorKind::NotFound,
                    format!(
                        "the directory contains none of {}",
                        CONFIG_FILE_NAMES.join(", ")
                    ),
                ),
                path,
            }),
        };
    }
    let Some(base) = xdg_base(env, "XDG_CONFIG_HOME", ".config")? else {
        return Ok(None);
    };
    let directory = base.join(CONFIG_DIR_NAME);
    match file_in(&directory)? {
        Some(file) => Ok(Some(file)),
        None if is_dangling_symlink(&directory) => Err(ConfigError::Read {
            path: directory.join(CONFIG_FILE_NAME),
            source: io::Error::new(
                ErrorKind::NotFound,
                format!("{} is a dangling symlink", directory.display()),
            ),
        }),
        None => Ok(None),
    }
}

/// The configuration file in a directory, if there is one. Two files would leave the choice open.
fn file_in(directory: &Path) -> Result<Option<PathBuf>, ConfigError> {
    let mut found = Vec::new();
    for name in CONFIG_FILE_NAMES {
        let candidate = directory.join(name);
        // Inspect the entry itself so a dangling symlink is reported when loaded, not skipped.
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => found.push(candidate),
            // NotADirectory also proves absence, for example with HOME=/dev/null service accounts.
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(source) => {
                return Err(ConfigError::Read {
                    path: candidate,
                    source,
                });
            }
        }
    }
    if found.len() > 1 {
        return Err(ConfigError::Ambiguous(directory.to_path_buf()));
    }
    Ok(found.pop())
}

fn is_dangling_symlink(path: &Path) -> bool {
    path.is_symlink()
        && std::fs::metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
}

fn load_config_file(path: &Path) -> Result<ConfigFile, ConfigError> {
    let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    if is_yaml(path) {
        let fail = |message: String| ConfigError::ParseYaml {
            path: path.to_path_buf(),
            message,
        };
        // Comments alone are an empty configuration, like {} in JSON.
        if raw.lines().all(|line| {
            let line = line.trim();
            line.is_empty() || line.starts_with('#') || line == "---" || line == "..."
        }) {
            return Ok(ConfigFile::default());
        }
        let value = crate::yaml::parse(&raw).map_err(fail)?;
        let version = value.get("schemaVersion").and_then(Value::as_number);
        if let Some(version) = version.and_then(unsupported) {
            return Err(ConfigError::Invalid(vec![schema_version_issue(version)]));
        }
        return deserialize_object(value).map_err(|error| fail(error.to_string()));
    }
    parse_object(&raw).map_err(|source| match unsupported_schema_version(&raw) {
        Some(version) => ConfigError::Invalid(vec![schema_version_issue(version)]),
        None => ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        },
    })
}

/// Files ending in .yaml or .yml are YAML. All others are JSON.
fn is_yaml(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("yaml") || extension.eq_ignore_ascii_case("yml")
        })
}

fn parse_object<T: DeserializeOwned>(raw: &str) -> serde_json::Result<T> {
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let value = deserialize_object(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

/// Read only the schema version, so files from other versions are not reported as malformed.
fn unsupported_schema_version(raw: &str) -> Option<serde_json::Number> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Header {
        schema_version: serde_json::Number,
    }

    unsupported(&parse_object::<Header>(raw).ok()?.schema_version)
}

/// A whole number other than the supported schema version.
fn unsupported(version: &serde_json::Number) -> Option<serde_json::Number> {
    let is_integer = version.is_i64() || version.is_u64();
    (is_integer && version.as_u64() != Some(u64::from(SCHEMA_VERSION))).then(|| version.clone())
}

fn schema_version_issue(version: impl Display) -> String {
    format!("schemaVersion: unsupported version {version}; supported version is {SCHEMA_VERSION}")
}

fn derive_data_dir(mode: Mode, env: &EnvMap) -> Result<PathBuf, ConfigError> {
    match mode {
        Mode::Rootful => Ok(PathBuf::from(SYSTEM_DATA_DIR)),
        Mode::Rootless => match xdg_base(env, "XDG_DATA_HOME", ".local/share")? {
            Some(base) => Ok(base.join(CONFIG_DIR_NAME)),
            None => Err(ConfigError::RootlessDataDir),
        },
    }
}

fn xdg_base(
    env: &EnvMap,
    variable: &'static str,
    home_suffix: &str,
) -> Result<Option<PathBuf>, ConfigError> {
    if let Some(raw) = env.get(variable).filter(|raw| !raw.is_empty()) {
        let path = PathBuf::from(raw.as_str());
        if !path.is_absolute() {
            return Err(ConfigError::Env {
                key: variable,
                message: "must be an absolute path".to_owned(),
            });
        }
        return Ok(Some(path));
    }
    if let Some(raw) = env.get("HOME").filter(|raw| !raw.is_empty()) {
        let home = PathBuf::from(raw.as_str());
        if !home.is_absolute() {
            return Err(ConfigError::Env {
                key: "HOME",
                message: "must be an absolute path".to_owned(),
            });
        }
        return Ok(Some(home.join(home_suffix)));
    }
    Ok(None)
}

fn validate(
    schema_version: &u32,
    data_dir: &Path,
    port: u16,
    snapshot_interval_minutes: u32,
    snapshot_retention: u32,
    updates: &UpdatesConfig,
) -> Result<(), ConfigError> {
    let mut issues = Vec::new();
    if *schema_version != SCHEMA_VERSION {
        issues.push(schema_version_issue(schema_version));
    }
    validate_data_dir(data_dir, &mut issues);
    if port == 0 {
        issues.push("api.port: must be at least 1".to_owned());
    }
    if snapshot_interval_minutes == 0 {
        issues.push("datastore.snapshotIntervalMinutes: must be at least 1".to_owned());
    }
    if snapshot_retention == 0 {
        issues.push("datastore.snapshotRetention: must be at least 1".to_owned());
    }
    match &updates.source {
        Some(source) if !source.starts_with('/') && !is_website(source) => {
            let expected = "must be a URL that starts with https://, without a user and a query, \
                            or an absolute path";
            issues.push(format!("updates.source: {expected} (got {source:?})"));
        }
        None if updates.automatic => {
            issues.push("updates.automatic: needs updates.source".to_owned());
        }
        _ => {}
    }
    if let Some(key) = &updates.public_key
        && minisign_verify::PublicKey::from_base64(key).is_err()
    {
        let expected = "must be the second line of a public key of minisign";
        issues.push(format!("updates.publicKey: {expected}"));
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::Invalid(issues))
    }
}

fn validate_data_dir(path: &Path, issues: &mut Vec<String>) {
    if path.to_str().is_none() {
        issues.push(format!(
            "dataDir: must be valid UTF-8 (got {})",
            path.display()
        ));
    }
    if !path.is_absolute() {
        issues.push(format!(
            "dataDir: must be an absolute path (got {})",
            path.display()
        ));
        return;
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        issues.push(format!(
            "dataDir: must not contain '..' components (got {})",
            path.display()
        ));
    }
    if !path
        .components()
        .any(|component| matches!(component, Component::Normal(_)))
    {
        issues.push(format!(
            "dataDir: must not be the filesystem root (got {})",
            path.display()
        ));
    }
}

/// Whether files can be downloaded from below a URL.
fn is_website(url: &str) -> bool {
    let is_secure = url.starts_with("https://") && !url.contains(['?', '#']);
    is_secure
        && url.parse::<hyper::Uri>().is_ok_and(|url| {
            let is_plain = |authority: &str| !authority.contains('@');
            url.host().is_some_and(|host| !host.is_empty())
                && url
                    .authority()
                    .is_some_and(|authority| is_plain(authority.as_str()))
        })
}
