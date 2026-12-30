use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use kubelik::config::{
    ApiConfig, ConfigError, ConfigOverrides, DatastoreConfig, EnvMap, LogFormat, LogLevel, Mode,
    Profile, ResolvedConfig, Source, resolve_config,
};
use tempfile::TempDir;

fn tempdir() -> TempDir {
    tempfile::tempdir().expect("create temp directory")
}

fn env(pairs: &[(&str, &str)]) -> EnvMap {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test path is valid UTF-8")
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory");
    }
    fs::write(path, contents).expect("write test file");
}

fn write_config(dir: &TempDir, name: &str, contents: &str) -> PathBuf {
    let path = dir.path().join(name);
    write_file(&path, contents);
    path
}

fn resolve_with_file(file: &Path, environment: &EnvMap) -> Result<ResolvedConfig, ConfigError> {
    resolve_config(
        &ConfigOverrides {
            config_path: Some(file.to_path_buf()),
            ..ConfigOverrides::default()
        },
        environment,
    )
}

#[test]
fn profiles_supply_mode_log_level_and_data_dir_defaults() {
    let dir = tempdir();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).expect("create home");
    let xdg_data = dir.path().join("xdg-data");
    let environment = env(&[
        ("HOME", path_str(&home)),
        ("XDG_DATA_HOME", path_str(&xdg_data)),
    ]);

    let cases = [
        (
            Profile::Dev,
            Mode::Rootless,
            LogLevel::Debug,
            xdg_data.join("kubelik"),
        ),
        (
            Profile::Home,
            Mode::Rootless,
            LogLevel::Info,
            xdg_data.join("kubelik"),
        ),
        (
            Profile::Edge,
            Mode::Rootful,
            LogLevel::Info,
            PathBuf::from("/var/lib/kubelik"),
        ),
    ];

    for (profile, expected_mode, expected_log_level, expected_data_dir) in cases {
        let resolved = resolve_config(
            &ConfigOverrides {
                profile: Some(profile),
                ..ConfigOverrides::default()
            },
            &environment,
        )
        .expect("resolve configuration");

        assert_eq!(resolved.effective.schema_version, 1);
        assert_eq!(resolved.effective.profile, profile);
        assert_eq!(resolved.effective.mode, expected_mode);
        assert_eq!(resolved.effective.log_level, expected_log_level);
        assert_eq!(resolved.effective.data_dir, expected_data_dir);
        assert_eq!(
            resolved.effective.api,
            ApiConfig {
                bind_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 6443,
            }
        );
        assert_eq!(
            resolved.effective.datastore,
            DatastoreConfig {
                snapshot_interval_minutes: 60,
                snapshot_retention: 24,
            }
        );

        assert_eq!(resolved.sources["schemaVersion"], Source::Builtin);
        assert_eq!(resolved.sources["profile"], Source::Flag);
        assert_eq!(resolved.sources["mode"], Source::Profile);
        assert_eq!(resolved.sources["dataDir"], Source::Derived);
        assert_eq!(resolved.sources["logLevel"], Source::Profile);
        assert_eq!(resolved.sources["api.bindAddress"], Source::Builtin);
        assert_eq!(resolved.sources["api.port"], Source::Builtin);
        assert_eq!(
            resolved.sources["datastore.snapshotIntervalMinutes"],
            Source::Builtin
        );
        assert_eq!(
            resolved.sources["datastore.snapshotRetention"],
            Source::Builtin
        );
        assert!(resolved.config_file.is_none());
    }
}

#[test]
fn file_values_apply_and_report_file_sources() {
    let dir = tempdir();
    let data_dir = dir.path().join("state");
    let file = write_config(
        &dir,
        "config.json",
        &format!(
            r#"{{
                "schemaVersion": 1,
                "profile": "dev",
                "mode": "rootful",
                "dataDir": "{}",
                "logLevel": "trace",
                "logFormat": "json",
                "api": {{ "bindAddress": "::1", "port": 8443 }},
                "datastore": {{
                    "snapshotIntervalMinutes": 15,
                    "snapshotRetention": 5
                }}
            }}"#,
            data_dir.display()
        ),
    );

    let resolved = resolve_with_file(&file, &EnvMap::new()).expect("resolve configuration");

    assert_eq!(resolved.effective.profile, Profile::Dev);
    assert_eq!(resolved.effective.mode, Mode::Rootful);
    assert_eq!(resolved.effective.data_dir, data_dir);
    assert_eq!(resolved.effective.log_level, LogLevel::Trace);
    assert_eq!(resolved.effective.log_format, LogFormat::Json);
    assert_eq!(
        resolved.effective.api.bind_address,
        "::1".parse::<IpAddr>().expect("valid IP literal")
    );
    assert_eq!(resolved.effective.api.port, 8443);
    assert_eq!(resolved.effective.datastore.snapshot_interval_minutes, 15);
    assert_eq!(resolved.effective.datastore.snapshot_retention, 5);

    for key in [
        "schemaVersion",
        "profile",
        "mode",
        "dataDir",
        "logLevel",
        "logFormat",
        "api.bindAddress",
        "api.port",
        "datastore.snapshotIntervalMinutes",
        "datastore.snapshotRetention",
    ] {
        assert_eq!(resolved.sources[key], Source::File, "source for {key}");
    }
    assert_eq!(resolved.config_file.as_deref(), Some(file.as_path()));
}

#[test]
fn data_dir_derivation_follows_mode_and_xdg_rules() {
    let dir = tempdir();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).expect("create home");
    let xdg_data = dir.path().join("xdg-data");

    let with_xdg = env(&[
        ("HOME", path_str(&home)),
        ("XDG_DATA_HOME", path_str(&xdg_data)),
    ]);
    let resolved = resolve_config(&ConfigOverrides::default(), &with_xdg).expect("resolve");
    assert_eq!(resolved.effective.data_dir, xdg_data.join("kubelik"));
    assert_eq!(resolved.sources["dataDir"], Source::Derived);

    let home_only = env(&[("HOME", path_str(&home))]);
    let resolved = resolve_config(&ConfigOverrides::default(), &home_only).expect("resolve");
    assert_eq!(
        resolved.effective.data_dir,
        home.join(".local/share/kubelik")
    );

    let rootful = ConfigOverrides {
        mode: Some(Mode::Rootful),
        ..ConfigOverrides::default()
    };
    let resolved = resolve_config(&rootful, &with_xdg).expect("resolve");
    assert_eq!(
        resolved.effective.data_dir,
        PathBuf::from("/var/lib/kubelik")
    );
    assert_eq!(resolved.sources["dataDir"], Source::Derived);

    let error = resolve_config(&ConfigOverrides::default(), &EnvMap::new())
        .expect_err("rootless dataDir requires an environment");
    assert!(matches!(error, ConfigError::RootlessDataDir));

    let relative_xdg = env(&[
        ("HOME", path_str(&home)),
        ("XDG_DATA_HOME", "relative/data"),
    ]);
    let error = resolve_config(&ConfigOverrides::default(), &relative_xdg)
        .expect_err("relative XDG_DATA_HOME must be rejected");
    match error {
        ConfigError::Env { key, .. } => assert_eq!(key, "XDG_DATA_HOME"),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn data_dir_validation_rejects_unsafe_paths() {
    let dir = tempdir();
    let cases = [
        ("relative", "relative/state", "absolute"),
        ("root", "/", "filesystem root"),
        ("parent", "/var/lib/../state", "'..'"),
    ];

    for (name, value, expected_fragment) in cases {
        let file = write_config(
            &dir,
            &format!("{name}.json"),
            &format!(r#"{{"dataDir": "{}"}}"#, value),
        );
        let error =
            resolve_with_file(&file, &EnvMap::new()).expect_err("invalid dataDir must be rejected");
        match error {
            ConfigError::Invalid(issues) => assert!(
                issues
                    .iter()
                    .any(|issue| issue.contains("dataDir") && issue.contains(expected_fragment)),
                "issues for {value}: {issues:?}"
            ),
            other => panic!("unexpected error for {value}: {other}"),
        }
    }
}

#[test]
fn config_file_selection_prefers_flag_then_env_then_xdg_then_home() {
    let dir = tempdir();
    let home = dir.path().join("home");
    let xdg_config = dir.path().join("xdg-config");
    let xdg_data = dir.path().join("xdg-data");
    let home_file = home.join(".config/kubelik/config.json");
    let xdg_file = xdg_config.join("kubelik/config.json");
    write_file(&home_file, r#"{"api": {"port": 7004}}"#);
    write_file(&xdg_file, r#"{"api": {"port": 7003}}"#);
    let flag_file = write_config(&dir, "flag.json", r#"{"api": {"port": 7001}}"#);
    let env_file = write_config(&dir, "env.json", r#"{"api": {"port": 7002}}"#);

    let base = env(&[
        ("HOME", path_str(&home)),
        ("XDG_CONFIG_HOME", path_str(&xdg_config)),
        ("XDG_DATA_HOME", path_str(&xdg_data)),
    ]);
    let mut with_env_config = base.clone();
    with_env_config.insert("KBK_CONFIG".to_owned(), path_str(&env_file).to_owned());

    let flag_overrides = ConfigOverrides {
        config_path: Some(flag_file.clone()),
        ..ConfigOverrides::default()
    };
    let resolved =
        resolve_config(&flag_overrides, &with_env_config).expect("resolve with flag config");
    assert_eq!(resolved.effective.api.port, 7001);
    assert_eq!(resolved.config_file.as_deref(), Some(flag_file.as_path()));

    let resolved = resolve_config(&ConfigOverrides::default(), &with_env_config)
        .expect("resolve with env config");
    assert_eq!(resolved.effective.api.port, 7002);
    assert_eq!(resolved.config_file.as_deref(), Some(env_file.as_path()));

    let resolved =
        resolve_config(&ConfigOverrides::default(), &base).expect("resolve with xdg config");
    assert_eq!(resolved.effective.api.port, 7003);
    assert_eq!(resolved.config_file.as_deref(), Some(xdg_file.as_path()));

    let home_only_env = env(&[
        ("HOME", path_str(&home)),
        ("XDG_DATA_HOME", path_str(&xdg_data)),
    ]);
    let resolved = resolve_config(&ConfigOverrides::default(), &home_only_env)
        .expect("resolve with home config");
    assert_eq!(resolved.effective.api.port, 7004);
    assert_eq!(resolved.config_file.as_deref(), Some(home_file.as_path()));

    let empty_home = dir.path().join("empty-home");
    fs::create_dir_all(&empty_home).expect("create empty home");
    let empty_env = env(&[("HOME", path_str(&empty_home))]);
    let resolved =
        resolve_config(&ConfigOverrides::default(), &empty_env).expect("resolve defaults");
    assert_eq!(resolved.effective.api.port, 6443);
    assert!(resolved.config_file.is_none());
}

#[test]
fn config_discovery_errors_and_xdg_config_is_authoritative() {
    let dir = tempdir();
    let home = dir.path().join("home");
    let xdg_config = dir.path().join("xdg-config");
    let xdg_data = dir.path().join("xdg-data");
    write_file(
        &home.join(".config/kubelik/config.json"),
        r#"{"api": {"port": 7004}}"#,
    );
    fs::create_dir_all(xdg_config.join("kubelik")).expect("create empty xdg config dir");

    let base = env(&[
        ("HOME", path_str(&home)),
        ("XDG_CONFIG_HOME", path_str(&xdg_config)),
        ("XDG_DATA_HOME", path_str(&xdg_data)),
    ]);

    let resolved =
        resolve_config(&ConfigOverrides::default(), &base).expect("resolve without config file");
    assert_eq!(resolved.effective.api.port, 6443);
    assert!(resolved.config_file.is_none());

    let relative_config = env(&[
        ("HOME", path_str(&home)),
        ("XDG_CONFIG_HOME", "relative/config"),
        ("XDG_DATA_HOME", path_str(&xdg_data)),
    ]);
    let error = resolve_config(&ConfigOverrides::default(), &relative_config)
        .expect_err("relative XDG_CONFIG_HOME must be rejected");
    match error {
        ConfigError::Env { key, .. } => assert_eq!(key, "XDG_CONFIG_HOME"),
        other => panic!("unexpected error: {other}"),
    }

    let mut empty_config_var = base.clone();
    empty_config_var.insert("KBK_CONFIG".to_owned(), String::new());
    let error = resolve_config(&ConfigOverrides::default(), &empty_config_var)
        .expect_err("empty KBK_CONFIG must be rejected");
    match error {
        ConfigError::Env { key, .. } => assert_eq!(key, "KBK_CONFIG"),
        other => panic!("unexpected error: {other}"),
    }

    let missing_flag = dir.path().join("missing.json");
    let overrides = ConfigOverrides {
        config_path: Some(missing_flag.clone()),
        ..ConfigOverrides::default()
    };
    let error = resolve_config(&overrides, &base).expect_err("missing explicit config must fail");
    match error {
        ConfigError::Read { path, .. } => assert_eq!(path, missing_flag),
        other => panic!("unexpected error: {other}"),
    }

    let missing_env_path = dir.path().join("also-missing.json");
    let mut missing_env = base.clone();
    missing_env.insert(
        "KBK_CONFIG".to_owned(),
        path_str(&missing_env_path).to_owned(),
    );
    let error = resolve_config(&ConfigOverrides::default(), &missing_env)
        .expect_err("missing KBK_CONFIG must fail");
    match error {
        ConfigError::Read { path, .. } => assert_eq!(path, missing_env_path),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn unknown_fields_are_rejected_in_config_files() {
    let dir = tempdir();
    let cases = [
        (
            "top-level",
            r#"{"logLevel":"info","unexpected":true}"#,
            "unexpected",
        ),
        (
            "api",
            r#"{"api":{"port":6443,"bindAdress":"127.0.0.1"}}"#,
            "bindAdress",
        ),
        (
            "datastore",
            r#"{"datastore":{"snapshotRetention":5,"snapshots":3}}"#,
            "snapshots",
        ),
    ];

    for (name, contents, field) in cases {
        let file = write_config(&dir, &format!("{name}.json"), contents);
        let error =
            resolve_with_file(&file, &EnvMap::new()).expect_err("unknown fields must be rejected");
        match error {
            ConfigError::Parse { source, .. } => {
                let message = source.to_string();
                assert!(
                    message.contains("unknown field"),
                    "parse error for {name}: {message}"
                );
                assert!(message.contains(field), "parse error for {name}: {message}");
            }
            other => panic!("unexpected error for {name}: {other}"),
        }
    }
}

#[test]
fn malformed_value_types_and_enum_values_are_rejected() {
    let dir = tempdir();
    let cases = [
        ("port-string", r#"{"api":{"port":"6443"}}"#),
        ("port-negative", r#"{"api":{"port":-1}}"#),
        ("port-overflow", r#"{"api":{"port":65536}}"#),
        (
            "snapshot-float",
            r#"{"datastore":{"snapshotRetention":1.5}}"#,
        ),
        ("profile-case", r#"{"profile":"Dev"}"#),
        ("profile-unknown", r#"{"profile":"workstation"}"#),
        ("mode-unknown", r#"{"mode":"root"}"#),
        ("log-level-unknown", r#"{"logLevel":"verbose"}"#),
        ("bind-invalid", r#"{"api":{"bindAddress":"not-an-ip"}}"#),
        ("schema-version-string", r#"{"schemaVersion":"1"}"#),
    ];

    for (name, contents) in cases {
        let file = write_config(&dir, &format!("{name}.json"), contents);
        let error =
            resolve_with_file(&file, &EnvMap::new()).expect_err("malformed value must be rejected");
        assert!(
            matches!(error, ConfigError::Parse { .. }),
            "expected parse error for {name}, got {error:?}"
        );
    }
}

#[test]
fn config_file_accepts_empty_and_partial_documents() {
    let dir = tempdir();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).expect("create home");
    let environment = env(&[("HOME", path_str(&home))]);

    for contents in ["{}", r#"{"api":{}}"#, r#"{"datastore":{}}"#] {
        let file = write_config(&dir, "partial.json", contents);
        let resolved =
            resolve_with_file(&file, &environment).expect("partial config should be valid");
        assert_eq!(resolved.effective.api.port, 6443);
        assert_eq!(
            resolved.effective.data_dir,
            home.join(".local/share/kubelik")
        );
        assert_eq!(resolved.sources["schemaVersion"], Source::Builtin);
    }
}

#[test]
fn semantic_validation_reports_all_problems_together() {
    let dir = tempdir();
    let file = write_config(
        &dir,
        "invalid.json",
        r#"{
            "schemaVersion": 2,
            "dataDir": "relative/state",
            "api": { "port": 0 },
            "datastore": {
                "snapshotIntervalMinutes": 0,
                "snapshotRetention": 0
            }
        }"#,
    );

    let error = resolve_with_file(&file, &EnvMap::new())
        .expect_err("invalid configuration must be rejected");
    match error {
        ConfigError::Invalid(issues) => {
            let expected = [
                "schemaVersion",
                "dataDir",
                "api.port",
                "datastore.snapshotIntervalMinutes",
                "datastore.snapshotRetention",
            ];
            assert_eq!(issues.len(), expected.len(), "issues: {issues:?}");
            for (issue, fragment) in issues.iter().zip(expected) {
                assert!(
                    issue.contains(fragment),
                    "issue {issue:?} should mention {fragment}"
                );
            }
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn semantic_validation_applies_only_to_the_effective_configuration() {
    let dir = tempdir();
    let data_dir = dir.path().join("state");
    let file = write_config(
        &dir,
        "config.json",
        r#"{"dataDir":"relative/state","api":{"port":0}}"#,
    );

    let error = resolve_with_file(&file, &EnvMap::new())
        .expect_err("invalid effective configuration must be rejected");
    match error {
        ConfigError::Invalid(issues) => assert_eq!(issues.len(), 2, "issues: {issues:?}"),
        other => panic!("unexpected error: {other}"),
    }

    let overrides = ConfigOverrides {
        config_path: Some(file.clone()),
        data_dir: Some(data_dir.clone()),
        api_port: Some(6443),
        ..ConfigOverrides::default()
    };
    let resolved = resolve_config(&overrides, &EnvMap::new())
        .expect("overrides make the effective configuration valid");
    assert_eq!(resolved.effective.data_dir, data_dir);
    assert_eq!(resolved.effective.api.port, 6443);
    assert_eq!(resolved.sources["dataDir"], Source::Flag);
    assert_eq!(resolved.sources["api.port"], Source::Flag);
}

#[test]
fn duplicate_keys_are_rejected() {
    let dir = tempdir();
    let file = write_config(
        &dir,
        "duplicate.json",
        r#"{"api":{"port":6443,"port":6444}}"#,
    );
    let error =
        resolve_with_file(&file, &EnvMap::new()).expect_err("duplicate keys must be rejected");
    match error {
        ConfigError::Parse { source, .. } => {
            let message = source.to_string();
            assert!(
                message.contains("duplicate field"),
                "parse error: {message}"
            );
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn invalid_environment_values_are_rejected() {
    let dir = tempdir();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).expect("create home");
    let base = env(&[("HOME", path_str(&home))]);
    let cases = [
        ("KBK_PROFILE", "workstation"),
        ("KBK_MODE", "sideways"),
        ("KBK_LOG_LEVEL", "verbose"),
        ("KBK_API_BIND", "not-an-ip"),
        ("KBK_API_PORT", "not-a-port"),
        ("KBK_SNAPSHOT_INTERVAL_MINUTES", "-1"),
        ("KBK_SNAPSHOT_RETENTION", "-1"),
    ];

    for (key, value) in cases {
        let mut environment = base.clone();
        environment.insert(key.to_owned(), value.to_owned());
        let error = resolve_config(&ConfigOverrides::default(), &environment)
            .expect_err("invalid environment value must be rejected");
        match error {
            ConfigError::Env {
                key: error_key,
                message,
            } => {
                assert_eq!(error_key, key);
                assert_eq!(
                    message.matches("invalid value").count(),
                    1,
                    "message for {key}: {message}"
                );
                assert_eq!(
                    message.contains("expected one of: "),
                    ["KBK_PROFILE", "KBK_MODE", "KBK_LOG_LEVEL"].contains(&key),
                    "message for {key}: {message}"
                );
            }
            other => panic!("unexpected error for {key}: {other}"),
        }
    }

    let mut overridden = base.clone();
    overridden.insert("KBK_API_PORT".to_owned(), "not-a-port".to_owned());
    let overrides = ConfigOverrides {
        api_port: Some(7000),
        ..ConfigOverrides::default()
    };
    let error = resolve_config(&overrides, &overridden)
        .expect_err("malformed environment values are rejected even when overridden");
    assert!(matches!(
        error,
        ConfigError::Env {
            key: "KBK_API_PORT",
            ..
        }
    ));
}

#[test]
fn unsupported_schema_version_is_reported_before_structural_errors() {
    let dir = tempdir();
    for (name, contents, version) in [
        ("future", r#"{"newField":1,"schemaVersion":2}"#, "2"),
        ("negative", r#"{"schemaVersion":-1}"#, "-1"),
        ("large", r#"{"schemaVersion":4294967297}"#, "4294967297"),
    ] {
        let file = write_config(&dir, &format!("{name}.json"), contents);
        let error = resolve_with_file(&file, &EnvMap::new())
            .expect_err("unsupported schema version must be rejected");
        match error {
            ConfigError::Invalid(issues) => {
                assert_eq!(issues.len(), 1, "issues for {name}: {issues:?}");
                assert!(
                    issues[0].contains(&format!("unsupported version {version};")),
                    "issues for {name}: {issues:?}"
                );
            }
            other => panic!("unexpected error for {name}: {other}"),
        }
    }
}

#[test]
fn arrays_and_nulls_are_rejected_in_config_files() {
    let dir = tempdir();
    let cases = [
        (
            "root-array",
            r#"[1,"dev","rootless","/state","info",{},{}]"#,
        ),
        ("root-null", "null"),
        ("api-array", r#"{"api":["0.0.0.0",80]}"#),
        ("datastore-array", r#"{"datastore":[60,24]}"#),
        ("schema-version-null", r#"{"schemaVersion":null}"#),
        ("profile-null", r#"{"profile":null}"#),
        ("mode-null", r#"{"mode":null}"#),
        ("data-dir-null", r#"{"dataDir":null}"#),
        ("log-level-null", r#"{"logLevel":null}"#),
        ("api-null", r#"{"api":null}"#),
        ("bind-null", r#"{"api":{"bindAddress":null}}"#),
        ("port-null", r#"{"api":{"port":null}}"#),
        ("dns-null", r#"{"addons":{"dns":null}}"#),
        ("ingress-null", r#"{"addons":{"ingress":null}}"#),
        ("balancer-null", r#"{"addons":{"loadBalancer":null}}"#),
        ("storage-null", r#"{"addons":{"storage":null}}"#),
        ("datastore-null", r#"{"datastore":null}"#),
        (
            "interval-null",
            r#"{"datastore":{"snapshotIntervalMinutes":null}}"#,
        ),
        (
            "retention-null",
            r#"{"datastore":{"snapshotRetention":null}}"#,
        ),
    ];

    for (name, contents) in cases {
        let file = write_config(&dir, &format!("{name}.json"), contents);
        let error = resolve_with_file(&file, &EnvMap::new()).expect_err("value must be rejected");
        match error {
            ConfigError::Parse { source, .. } => {
                assert_eq!(source.line(), 1, "parse error for {name}: {source}");
            }
            other => panic!("unexpected error for {name}: {other}"),
        }
    }
}

#[test]
fn discovery_treats_a_non_directory_home_as_having_no_config() {
    let dir = tempdir();
    let home = write_config(&dir, "home-file", "");
    let environment = env(&[
        ("HOME", path_str(&home)),
        ("XDG_DATA_HOME", path_str(dir.path())),
    ]);
    let resolved =
        resolve_config(&ConfigOverrides::default(), &environment).expect("resolve defaults");
    assert!(resolved.config_file.is_none());
}

#[test]
fn empty_data_dir_variable_is_rejected_unless_overridden() {
    let dir = tempdir();
    let environment = env(&[("KBK_DATA_DIR", "")]);
    let error = resolve_config(&ConfigOverrides::default(), &environment)
        .expect_err("empty KBK_DATA_DIR must be rejected");
    assert!(matches!(
        error,
        ConfigError::Env {
            key: "KBK_DATA_DIR",
            ..
        }
    ));

    let overrides = ConfigOverrides {
        data_dir: Some(dir.path().to_path_buf()),
        ..ConfigOverrides::default()
    };
    let resolved = resolve_config(&overrides, &environment).expect("flag overrides variable");
    assert_eq!(resolved.sources["dataDir"], Source::Flag);
}

#[test]
fn discovery_reports_a_dangling_config_directory_symlink() {
    let dir = tempdir();
    let target = dir.path().join("dotfiles");
    let link = dir.path().join("kubelik");
    std::os::unix::fs::symlink(&target, &link).expect("create symlink");
    let environment = env(&[
        ("XDG_CONFIG_HOME", path_str(dir.path())),
        ("XDG_DATA_HOME", path_str(dir.path())),
    ]);

    let error = resolve_config(&ConfigOverrides::default(), &environment)
        .expect_err("dangling config directory must be rejected");
    assert!(matches!(error, ConfigError::Read { .. }), "{error}");
    assert!(error.to_string().contains("dangling symlink"), "{error}");

    std::fs::create_dir(&target).expect("create symlink target");
    let resolved = resolve_config(&ConfigOverrides::default(), &environment)
        .expect("a linked directory without a config file is valid");
    assert!(resolved.config_file.is_none());
}

#[test]
fn enum_fields_accept_only_strings() {
    let dir = tempdir();
    for (field, name) in [
        ("profile", "dev"),
        ("mode", "rootful"),
        ("logLevel", "warn"),
        ("logFormat", "json"),
    ] {
        for value in [format!(r#"{{"{name}":null}}"#), "null".to_owned()] {
            let contents = format!(r#"{{"{field}":{value}}}"#);
            let file = write_config(&dir, "config.json", &contents);
            let error = resolve_with_file(&file, &EnvMap::new())
                .expect_err("non-string enum value must be rejected");
            assert!(matches!(error, ConfigError::Parse { .. }), "{error}");
            assert!(
                error.to_string().contains("expected a string"),
                "error for {contents}: {error}"
            );
        }
    }
}

#[test]
fn updates_need_a_safe_source() {
    let dir = tempdir();
    let environment = env(&[("HOME", path_str(dir.path()))]);
    let key = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    for (updates, problem) in [
        (
            r#"{"source": "https://example.org/kubelik"}"#.to_owned(),
            None,
        ),
        (
            r#"{"source": "/srv/kubelik", "automatic": true}"#.to_owned(),
            None,
        ),
        (
            format!(r#"{{"channel": "lts", "publicKey": "{key}"}}"#),
            None,
        ),
        (
            r#"{"source": "http://example.org"}"#.to_owned(),
            Some("updates.source"),
        ),
        (
            r#"{"source": "kubelik"}"#.to_owned(),
            Some("updates.source"),
        ),
        (
            r#"{"source": "https://"}"#.to_owned(),
            Some("updates.source"),
        ),
        (
            r#"{"source": "https://user:secret@example.org"}"#.to_owned(),
            Some("updates.source"),
        ),
        (
            r#"{"source": "https://example.org/a?token=1"}"#.to_owned(),
            Some("updates.source"),
        ),
        (
            r#"{"automatic": true}"#.to_owned(),
            Some("updates.automatic"),
        ),
        (
            r#"{"publicKey": "key"}"#.to_owned(),
            Some("updates.publicKey"),
        ),
        (r#"{"channel": "nightly"}"#.to_owned(), Some("nightly")),
        (r#"{"url": "/srv"}"#.to_owned(), Some("url")),
    ] {
        let file = write_config(&dir, "config.json", &format!(r#"{{"updates": {updates}}}"#));
        let result = resolve_with_file(&file, &environment).map_err(|error| error.to_string());
        match (result, problem) {
            (Ok(_), None) => {}
            (Err(error), Some(problem)) => assert!(error.contains(problem), "{updates}: {error}"),
            (result, _) => panic!("{updates}: {result:?}"),
        }
    }
}

#[test]
fn update_settings_follow_the_precedence() {
    let dir = tempdir();
    let file = write_config(
        &dir,
        "config.json",
        r#"{"updates": {"source": "/file", "channel": "lts"}}"#,
    );
    let environment = env(&[
        ("HOME", path_str(dir.path())),
        ("KBK_UPDATE_SOURCE", "/environment"),
        ("KBK_UPDATE_AUTOMATIC", "true"),
    ]);
    let config = resolve_with_file(&file, &environment).expect("resolve");
    let updates = &config.effective.updates;
    assert_eq!(updates.source.as_deref(), Some("/environment"));
    assert_eq!(updates.channel.to_string(), "lts");
    assert!(updates.automatic);
    assert_eq!(config.sources["updates.channel"], Source::File);
}

#[test]
fn yaml_files_apply_like_json() {
    let dir = tempdir();
    let data_dir = dir.path().join("state");
    let contents = format!(
        "# Settings of this machine.\n\
         schemaVersion: 1\n\
         profile: dev\n\
         mode: rootful\n\
         dataDir: {}\n\
         logLevel: trace\n\
         logFormat: json\n\
         api:\n  bindAddress: \"::1\"\n  port: 8443\n\
         datastore:\n  snapshotIntervalMinutes: 15\n  snapshotRetention: 5\n",
        data_dir.display()
    );
    for name in ["config.yaml", "config.yml", "CONFIG.YAML"] {
        let file = write_config(&dir, name, &contents);
        let resolved = resolve_with_file(&file, &EnvMap::new()).expect("resolve YAML");
        assert_eq!(resolved.effective.profile, Profile::Dev, "{name}");
        assert_eq!(resolved.effective.mode, Mode::Rootful);
        assert_eq!(resolved.effective.data_dir, data_dir);
        assert_eq!(resolved.effective.log_level, LogLevel::Trace);
        assert_eq!(resolved.effective.log_format, LogFormat::Json);
        assert_eq!(
            resolved.effective.api.bind_address,
            "::1".parse::<IpAddr>().expect("valid IP literal")
        );
        assert_eq!(resolved.effective.api.port, 8443);
        assert_eq!(resolved.effective.datastore.snapshot_interval_minutes, 15);
        assert_eq!(resolved.effective.datastore.snapshot_retention, 5);
        assert_eq!(resolved.sources["api.port"], Source::File);
        assert_eq!(resolved.config_file.as_deref(), Some(file.as_path()));
    }
}

#[test]
fn yaml_files_with_only_comments_are_empty() {
    let dir = tempdir();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).expect("create home");
    let environment = env(&[("HOME", path_str(&home))]);
    for contents in [
        "",
        "# nothing yet\n",
        "---\n# nothing\n...\n",
        "{}\n",
        "api: {}\n",
    ] {
        let file = write_config(&dir, "empty.yaml", contents);
        let resolved = resolve_with_file(&file, &environment).expect("empty YAML is valid");
        assert_eq!(resolved.effective.api.port, 6443, "{contents:?}");
        assert_eq!(resolved.sources["schemaVersion"], Source::Builtin);
    }
}

#[test]
fn yaml_files_are_checked_as_strictly_as_json() {
    let dir = tempdir();
    let cases = [
        ("unknown-field", "colour: blue\n", "unknown field"),
        ("unknown-nested", "api:\n  colour: blue\n", "unknown field"),
        (
            "duplicate",
            "logLevel: info\nlogLevel: debug\n",
            "already set",
        ),
        ("wrong-type", "api:\n  port: high\n", "invalid type"),
        // YAML 1.1, as in Kubernetes: off is false, which is not a log level.
        ("boolean", "logLevel: off\n", "invalid type"),
        ("null", "dataDir:\n", "invalid type"),
        ("list", "- 1\n- 2\n", "invalid type"),
        ("scalar", "dev\n", "invalid type"),
        ("alias", "api: &a {}\ndatastore: *a\n", "aliases"),
        ("tag", "logLevel: !custom info\n", "tags"),
        (
            "documents",
            "logLevel: info\n---\nlogLevel: debug\n",
            "one document",
        ),
        ("syntax", "api: [\n", ""),
    ];
    for (name, contents, expected) in cases {
        let file = write_config(&dir, &format!("{name}.yaml"), contents);
        let error = resolve_with_file(&file, &EnvMap::new()).expect_err("must be rejected");
        match &error {
            ConfigError::ParseYaml { path, message } => {
                assert_eq!(path, &file);
                assert!(message.contains(expected), "{name}: {message}");
            }
            other => panic!("unexpected error for {name}: {other}"),
        }
        assert!(error.to_string().contains(path_str(&file)), "{error}");
    }

    let file = write_config(&dir, "version.yaml", "schemaVersion: 2\ncolour: blue\n");
    let error = resolve_with_file(&file, &EnvMap::new()).expect_err("version must be rejected");
    assert!(
        matches!(&error, ConfigError::Invalid(issues) if issues[0].contains("schemaVersion")),
        "{error}"
    );

    let file = write_config(&dir, "port.yaml", "api:\n  port: 0\n");
    let home = env(&[("HOME", path_str(dir.path()))]);
    let error = resolve_with_file(&file, &home).expect_err("port must be rejected");
    assert!(
        error.to_string().contains("api.port: must be at least 1"),
        "{error}"
    );
}

#[test]
fn other_file_names_are_json() {
    let dir = tempdir();
    let file = write_config(&dir, "settings.conf", "api:\n  port: 7001\n");
    let error = resolve_with_file(&file, &EnvMap::new()).expect_err("YAML in a JSON file");
    assert!(matches!(error, ConfigError::Parse { .. }), "{error}");
}

#[test]
fn discovery_finds_one_file_of_either_format() {
    let dir = tempdir();
    let xdg_config = dir.path().join("xdg-config");
    let directory = xdg_config.join("kubelik");
    let environment = env(&[
        ("XDG_CONFIG_HOME", path_str(&xdg_config)),
        ("XDG_DATA_HOME", path_str(&dir.path().join("data"))),
    ]);
    let resolve = || resolve_config(&ConfigOverrides::default(), &environment);

    for (name, contents) in [
        ("config.yaml", "api:\n  port: 7101\n"),
        ("config.yml", "api:\n  port: 7101\n"),
        ("config.json", r#"{"api": {"port": 7101}}"#),
    ] {
        let file = directory.join(name);
        write_file(&file, contents);
        let resolved = resolve().expect("resolve discovered file");
        assert_eq!(resolved.effective.api.port, 7101, "{name}");
        assert_eq!(resolved.config_file.as_deref(), Some(file.as_path()));
        fs::remove_file(&file).expect("remove file");
    }

    write_file(&directory.join("config.json"), "{}");
    write_file(&directory.join("config.yaml"), "{}\n");
    let error = resolve().expect_err("two files must be rejected");
    match &error {
        ConfigError::Ambiguous(path) => assert_eq!(path, &directory),
        other => panic!("unexpected error: {other}"),
    }
    assert!(error.to_string().contains("keep one"), "{error}");
}

#[test]
fn an_explicit_directory_stands_for_its_file() {
    let dir = tempdir();
    let directory = dir.path().join("etc");
    let file = directory.join("config.yaml");
    write_file(&file, "api:\n  port: 7201\n");
    let data = env(&[("XDG_DATA_HOME", path_str(&dir.path().join("data")))]);

    let resolved = resolve_with_file(&directory, &data).expect("resolve directory");
    assert_eq!(resolved.effective.api.port, 7201);
    assert_eq!(resolved.config_file.as_deref(), Some(file.as_path()));

    let mut with_env = data.clone();
    with_env.insert("KBK_CONFIG".to_owned(), path_str(&directory).to_owned());
    let resolved =
        resolve_config(&ConfigOverrides::default(), &with_env).expect("resolve KBK_CONFIG");
    assert_eq!(resolved.config_file.as_deref(), Some(file.as_path()));

    write_file(&directory.join("config.yml"), "{}\n");
    let error = resolve_with_file(&directory, &data).expect_err("two files must be rejected");
    assert!(matches!(error, ConfigError::Ambiguous(_)), "{error}");

    let empty = dir.path().join("empty");
    fs::create_dir_all(&empty).expect("create empty directory");
    let error = resolve_with_file(&empty, &data).expect_err("an empty directory is an error");
    match &error {
        ConfigError::Read { path, .. } => assert_eq!(path, &empty),
        other => panic!("unexpected error: {other}"),
    }
    assert!(error.to_string().contains("config.yaml"), "{error}");
}
