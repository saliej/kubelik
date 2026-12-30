use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Errors produced while discovering, parsing, or validating configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to parse config file {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to parse config file {path}: {message}")]
    ParseYaml { path: PathBuf, message: String },
    #[error(
        "{} contains more than one of config.json, config.yaml, and config.yml; keep one",
        .0.display()
    )]
    Ambiguous(PathBuf),
    #[error("invalid environment variable {key}: {message}")]
    Env { key: &'static str, message: String },
    #[error(
        "cannot determine rootless dataDir: set KBK_DATA_DIR, dataDir in the config file, or HOME"
    )]
    RootlessDataDir,
    #[error("invalid configuration:\n{}", format_issues(.0))]
    Invalid(Vec<String>),
}

fn format_issues(issues: &[String]) -> String {
    issues
        .iter()
        .map(|issue| format!("  - {issue}"))
        .collect::<Vec<_>>()
        .join("\n")
}
