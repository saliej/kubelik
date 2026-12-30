use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct TestEnv {
    dir: TempDir,
    home: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create temp directory");
        let home = dir.path().join("home");
        let xdg_config = dir.path().join("xdg-config");
        let xdg_data = dir.path().join("xdg-data");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&xdg_config).expect("create xdg config");
        fs::create_dir_all(&xdg_data).expect("create xdg data");
        Self {
            dir,
            home,
            xdg_config,
            xdg_data,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kbk"));
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().expect("run kbk")
    }

    fn write_config(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        write_file(&path, contents);
        path
    }

    fn data_dir_string(&self) -> String {
        self.xdg_data.join("kubelik").display().to_string()
    }
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory");
    }
    fs::write(path, contents).expect("write file");
}

fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON")
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "expected success, stderr: {}",
        stderr_text(output)
    );
}

#[test]
fn version_subcommand_reports_package_version() {
    let env = TestEnv::new();
    let output = env.run(&["version"]);
    assert_success(&output);
    assert_eq!(
        String::from_utf8(output.stdout).expect("utf8"),
        format!("kbk {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn config_show_returns_effective_defaults_as_json() {
    let env = TestEnv::new();
    let output = env.run(&["config", "show"]);
    assert_success(&output);

    let expected = json!({
        "schemaVersion": 1,
        "profile": "home",
        "mode": "rootless",
        "dataDir": env.data_dir_string(),
        "logLevel": "info",
        "logFormat": "text",
        "auditLog": "off",
        "api": {
            "bindAddress": "127.0.0.1",
            "port": 6443
        },
        "datastore": {
            "snapshotIntervalMinutes": 60,
            "snapshotRetention": 24
        },
        "addons": { "dns": true, "ingress": true, "loadBalancer": true, "storage": true },
        "updates": { "channel": "stable", "automatic": false }
    });
    assert_eq!(stdout_json(&output), expected);
    assert!(output.stderr.is_empty());
}

#[test]
fn config_show_applies_file_values_profile_defaults_and_sources() {
    let env = TestEnv::new();
    let data_dir = env.dir.path().join("state");
    let config = env.write_config(
        "config.json",
        &format!(
            r#"{{
                "schemaVersion": 1,
                "profile": "dev",
                "dataDir": "{}",
                "api": {{ "port": 7443 }}
            }}"#,
            data_dir.display()
        ),
    );

    let output = env
        .command()
        .arg("--config")
        .arg(&config)
        .args(["config", "show", "--sources"])
        .output()
        .expect("run kbk");
    assert_success(&output);
    let json = stdout_json(&output);

    assert_eq!(json.as_object().expect("object").len(), 3);
    let expected_config = json!({
        "schemaVersion": 1,
        "profile": "dev",
        "mode": "rootless",
        "dataDir": data_dir.display().to_string(),
        "logLevel": "debug",
        "logFormat": "text",
        "auditLog": "off",
        "api": {
            "bindAddress": "127.0.0.1",
            "port": 7443
        },
        "datastore": {
            "snapshotIntervalMinutes": 60,
            "snapshotRetention": 24
        },
        "addons": { "dns": true, "ingress": true, "loadBalancer": true, "storage": true },
        "updates": { "channel": "stable", "automatic": false }
    });
    assert_eq!(json["config"], expected_config);
    assert_eq!(json["configFile"], json!(config.display().to_string()));
    assert_eq!(
        json["sources"],
        json!({
            "schemaVersion": "file",
            "profile": "file",
            "mode": "profile",
            "dataDir": "file",
            "logLevel": "profile",
            "logFormat": "builtin",
            "auditLog": "builtin",
            "api.bindAddress": "builtin",
            "api.port": "file",
            "datastore.snapshotIntervalMinutes": "builtin",
            "datastore.snapshotRetention": "builtin",
            "addons.dns": "builtin",
            "addons.ingress": "builtin",
            "addons.loadBalancer": "builtin",
            "addons.storage": "builtin",
            "updates.channel": "builtin",
            "updates.automatic": "builtin"
        })
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn config_show_honors_flag_env_file_precedence() {
    let env = TestEnv::new();
    let data_dir = env.dir.path().join("flagged-state");
    let config = env.write_config(
        "config.json",
        r#"{
            "profile": "dev",
            "mode": "rootless",
            "logLevel": "info",
            "logFormat": "text",
            "api": { "bindAddress": "127.0.0.2", "port": 7000 },
            "datastore": { "snapshotIntervalMinutes": 15 }
        }"#,
    );

    let output = env
        .command()
        .arg("--config")
        .arg(&config)
        .args([
            "--log-level",
            "warn",
            "--api-bind",
            "127.0.0.9",
            "--api-port",
            "7200",
        ])
        .arg("--data-dir")
        .arg(&data_dir)
        .env("KBK_MODE", "rootful")
        .env("KBK_LOG_LEVEL", "debug")
        .env("KBK_API_PORT", "7100")
        .env("KBK_SNAPSHOT_RETENTION", "7")
        .env("KBK_ADDON_DNS", "false")
        .env("KBK_ADDON_INGRESS", "false")
        .env("KBK_ADDON_LOAD_BALANCER", "false")
        .env("KBK_ADDON_STORAGE", "false")
        .args(["config", "show", "--sources"])
        .output()
        .expect("run kbk");
    assert_success(&output);
    let json = stdout_json(&output);

    let expected_config = json!({
        "schemaVersion": 1,
        "profile": "dev",
        "mode": "rootful",
        "dataDir": data_dir.display().to_string(),
        "logLevel": "warn",
        "logFormat": "text",
        "auditLog": "off",
        "api": {
            "bindAddress": "127.0.0.9",
            "port": 7200
        },
        "datastore": {
            "snapshotIntervalMinutes": 15,
            "snapshotRetention": 7
        },
        "addons": { "dns": false, "ingress": false, "loadBalancer": false, "storage": false },
        "updates": { "channel": "stable", "automatic": false }
    });
    assert_eq!(json["config"], expected_config);
    assert_eq!(
        json["sources"],
        json!({
            "schemaVersion": "builtin",
            "profile": "file",
            "mode": "env",
            "dataDir": "flag",
            "logLevel": "flag",
            "logFormat": "file",
            "auditLog": "builtin",
            "api.bindAddress": "flag",
            "api.port": "flag",
            "datastore.snapshotIntervalMinutes": "file",
            "datastore.snapshotRetention": "env",
            "addons.dns": "env",
            "addons.ingress": "env",
            "addons.loadBalancer": "env",
            "addons.storage": "env",
            "updates.channel": "builtin",
            "updates.automatic": "builtin"
        })
    );
}

#[test]
fn config_show_sources_without_config_reports_derived_and_builtin_origins() {
    let env = TestEnv::new();
    let output = env.run(&["config", "show", "--sources"]);
    assert_success(&output);
    let json = stdout_json(&output);

    assert_eq!(json.as_object().expect("object").len(), 3);
    assert!(json["configFile"].is_null());
    assert_eq!(
        json["sources"],
        json!({
            "schemaVersion": "builtin",
            "profile": "builtin",
            "mode": "profile",
            "dataDir": "derived",
            "logLevel": "profile",
            "logFormat": "builtin",
            "auditLog": "builtin",
            "api.bindAddress": "builtin",
            "api.port": "builtin",
            "datastore.snapshotIntervalMinutes": "builtin",
            "datastore.snapshotRetention": "builtin",
            "addons.dns": "builtin",
            "addons.ingress": "builtin",
            "addons.loadBalancer": "builtin",
            "addons.storage": "builtin",
            "updates.channel": "builtin",
            "updates.automatic": "builtin"
        })
    );
    assert_eq!(json["config"]["dataDir"], json!(env.data_dir_string()));
}

#[test]
fn config_show_discovers_xdg_config_and_applies_edge_profile_defaults() {
    let env = TestEnv::new();
    write_file(
        &env.xdg_config.join("kubelik/config.json"),
        r#"{"profile": "edge"}"#,
    );

    let output = env.run(&["config", "show"]);
    assert_success(&output);
    let json = stdout_json(&output);
    assert_eq!(json["profile"], "edge");
    assert_eq!(json["mode"], "rootful");
    assert_eq!(json["logLevel"], "info");
    assert_eq!(json["dataDir"], "/var/lib/kubelik");
}

#[test]
fn explicit_config_flag_overrides_env_path_and_discovered_file() {
    let env = TestEnv::new();
    write_file(
        &env.xdg_config.join("kubelik/config.json"),
        r#"{"api": {"port": 7003}}"#,
    );
    let bad_env_path = env.dir.path().join("does-not-exist.json");
    let config = env.write_config("config.json", r#"{"api": {"port": 7001}}"#);

    let output = env
        .command()
        .env("KBK_CONFIG", &bad_env_path)
        .arg("--config")
        .arg(&config)
        .args(["config", "show"])
        .output()
        .expect("run kbk");
    assert_success(&output);
    let json = stdout_json(&output);
    assert_eq!(json["api"]["port"], 7001);
    assert_eq!(json["profile"], "home");
}

#[test]
fn config_show_loads_config_specified_by_kbk_config_env() {
    let env = TestEnv::new();
    write_file(
        &env.xdg_config.join("kubelik/config.json"),
        r#"{"api": {"port": 7003}}"#,
    );
    let config = env.write_config("env-config.json", r#"{"profile": "dev"}"#);

    let output = env
        .command()
        .env("KBK_CONFIG", &config)
        .args(["config", "show"])
        .output()
        .expect("run kbk");
    assert_success(&output);
    let json = stdout_json(&output);
    assert_eq!(json["profile"], "dev");
    assert_eq!(json["logLevel"], "debug");
    assert_eq!(json["api"]["port"], 6443);
}

#[test]
fn config_show_uses_home_config_and_data_defaults_without_xdg_vars() {
    let env = TestEnv::new();
    write_file(
        &env.home.join(".config/kubelik/config.json"),
        r#"{"api": {"port": 7555}}"#,
    );

    let output = env
        .command()
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .args(["config", "show"])
        .output()
        .expect("run kbk");
    assert_success(&output);
    let json = stdout_json(&output);
    assert_eq!(json["api"]["port"], 7555);
    assert_eq!(
        json["dataDir"],
        json!(env.home.join(".local/share/kubelik").display().to_string())
    );
}

#[test]
fn config_validate_accepts_a_valid_configuration() {
    let env = TestEnv::new();
    let data_dir = env.dir.path().join("state");
    let config = env.write_config(
        "config.json",
        &format!(
            r#"{{
                "schemaVersion": 1,
                "profile": "dev",
                "mode": "rootful",
                "dataDir": "{}",
                "logLevel": "trace",
                "api": {{ "bindAddress": "::1", "port": 65535 }},
                "datastore": {{
                    "snapshotIntervalMinutes": 1,
                    "snapshotRetention": 1
                }}
            }}"#,
            data_dir.display()
        ),
    );

    let output = env
        .command()
        .arg("--config")
        .arg(&config)
        .args(["config", "validate"])
        .output()
        .expect("run kbk");
    assert_success(&output);
    assert_eq!(
        String::from_utf8(output.stdout).expect("utf8"),
        "configuration is valid\n"
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn config_validate_reports_all_semantic_problems() {
    let env = TestEnv::new();
    let config = env.write_config(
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

    let output = env
        .command()
        .arg("--config")
        .arg(&config)
        .args(["config", "validate"])
        .output()
        .expect("run kbk");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());

    let stderr = stderr_text(&output);
    for fragment in [
        "error: invalid configuration:",
        "schemaVersion",
        "dataDir",
        "api.port",
        "datastore.snapshotIntervalMinutes",
        "datastore.snapshotRetention",
    ] {
        assert!(
            stderr.contains(fragment),
            "stderr should contain {fragment}: {stderr}"
        );
    }
    let issue_count = stderr
        .lines()
        .filter(|line| line.trim_start().starts_with("- "))
        .count();
    assert_eq!(issue_count, 5, "stderr: {stderr}");
}

#[test]
fn config_validate_reports_unknown_field_parse_errors_with_the_path() {
    let env = TestEnv::new();
    let config = env.write_config(
        "typo.json",
        r#"{"api": {"port": 6443, "bindAdress": "127.0.0.1"}}"#,
    );

    let output = env
        .command()
        .arg("--config")
        .arg(&config)
        .args(["config", "validate"])
        .output()
        .expect("run kbk");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());

    let stderr = stderr_text(&output);
    assert!(
        stderr.contains("failed to parse config file"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&config.display().to_string()),
        "stderr should include the config path: {stderr}"
    );
    assert!(stderr.contains("unknown field"), "stderr: {stderr}");
    assert!(stderr.contains("bindAdress"), "stderr: {stderr}");
}

#[test]
fn explicit_config_flag_missing_file_fails_without_falling_back() {
    let env = TestEnv::new();
    write_file(
        &env.xdg_config.join("kubelik/config.json"),
        r#"{"api": {"port": 7003}}"#,
    );
    let missing = env.dir.path().join("missing.json");

    let output = env
        .command()
        .arg("--config")
        .arg(&missing)
        .args(["config", "show"])
        .output()
        .expect("run kbk");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());

    let stderr = stderr_text(&output);
    assert!(
        stderr.contains("failed to read config file"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&missing.display().to_string()),
        "stderr should include the config path: {stderr}"
    );
}

#[test]
fn config_show_reports_invalid_environment_values() {
    let env = TestEnv::new();
    let output = env
        .command()
        .env("KBK_API_PORT", "not-a-port")
        .args(["config", "show"])
        .output()
        .expect("run kbk");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        stderr_text(&output).contains("invalid environment variable KBK_API_PORT"),
        "stderr: {}",
        stderr_text(&output)
    );
}

#[test]
fn config_show_reports_missing_home_for_rootless_data_dir() {
    let env = TestEnv::new();
    let output = env
        .command()
        .env_remove("HOME")
        .env_remove("XDG_DATA_HOME")
        .args(["config", "show"])
        .output()
        .expect("run kbk");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());

    let stderr = stderr_text(&output);
    assert!(
        stderr.contains("cannot determine rootless dataDir"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("HOME"), "stderr: {stderr}");
}

#[test]
fn config_validate_reports_a_discovered_dangling_symlink() {
    let env = TestEnv::new();
    let config = env.xdg_config.join("kubelik/config.json");
    fs::create_dir_all(config.parent().expect("parent")).expect("create config directory");
    symlink(env.dir.path().join("missing.json"), &config).expect("create symlink");

    let output = env.run(&["config", "validate"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = stderr_text(&output);
    assert!(
        stderr.contains("failed to read config file")
            && stderr.contains(&config.display().to_string()),
        "stderr: {stderr}"
    );
}

#[test]
fn config_commands_reject_a_non_utf8_data_dir() {
    let env = TestEnv::new();
    for subcommand in ["validate", "show"] {
        let output = env
            .command()
            .args(["config", subcommand, "--data-dir"])
            .arg(OsStr::from_bytes(b"/tmp/\xff"))
            .output()
            .expect("run kbk");
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = stderr_text(&output);
        assert!(
            stderr.contains("dataDir: must be valid UTF-8"),
            "stderr for {subcommand}: {stderr}"
        );
    }
}

#[test]
fn config_validate_warns_about_unknown_kbk_variables_without_failing() {
    let env = TestEnv::new();
    let output = env
        .command()
        .env("KBK_LOG_LEVEL", "info")
        .env("KBK_LOGLEVEL", "secret-value")
        .env(OsStr::from_bytes(b"KBK_\xff"), "secret-value")
        .env("UNRELATED", "secret-value")
        .args(["config", "validate"])
        .output()
        .expect("run kbk");
    assert_success(&output);
    assert_eq!(output.stdout, b"configuration is valid\n");
    let stderr = stderr_text(&output);
    assert_eq!(stderr.lines().count(), 2, "stderr: {stderr}");
    assert!(
        stderr.contains("warning: ignoring unknown environment variable \"KBK_LOGLEVEL\""),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("secret-value"), "stderr: {stderr}");
}

#[test]
fn status_needs_a_running_server() {
    let env = TestEnv::new();
    let output = env.run(&["status"]);
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(error.contains("--data-dir select another one"), "{error}");
    assert!(output.stdout.is_empty());
}
