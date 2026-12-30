use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use thiserror::Error;
use time::OffsetDateTime;

use crate::VERSION;
use crate::agent::VOLUMES;
use crate::agent::namespace::{self, Internal};
use crate::backup::{self, BackupError};
use crate::client::{self, ClientError};
use crate::config::{
    AuditLog, Channel, ConfigError, ConfigOverrides, EffectiveConfig, LogFormat, LogLevel, Mode,
    Profile, ResolvedConfig, Source, process_environment, resolve_config, unknown_environment_keys,
};
use crate::server::{self, ServerError};
use crate::upgrade::{self, HEALTH_TIMEOUT, Outcome, Release, Request, UpgradeError};
use crate::{container, debug, doctor};

#[derive(Debug, Parser)]
#[command(
    name = "kbk",
    version,
    about = "kubelik — a lightweight Kubernetes distribution for your own machine",
    arg_required_else_help = true
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    overrides: GlobalOverrides,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the kbk version
    Version {
        /// Print more details as JSON
        #[arg(long)]
        json: bool,
    },
    /// Run the kubelik server
    Server,
    /// Show whether the server and its add-ons work
    ///
    /// The exit code is 0 only if everything works.
    Status {
        /// Print the status as JSON
        #[arg(long)]
        json: bool,
    },
    /// Look for problems of the machine and the server, and explain how to solve them
    ///
    /// Works without a running server. The exit code is 0 unless something fails.
    Doctor {
        /// Print the results as JSON
        #[arg(long)]
        json: bool,
    },
    /// Collect logs, objects, and facts about the machine in a file, to find a problem
    ///
    /// Secrets, ConfigMaps, keys, and variables of containers are not included.
    Debug {
        /// The new file or an existing directory
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Save the state of the cluster in a file
    ///
    /// The file contains all API objects, including Secrets, and the keys of the cluster. Keep it
    /// private. The files of persistent volumes are not part of it. The server can run meanwhile.
    Backup {
        /// The new file or an existing directory, or - for the standard output
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Write the objects that people created, so that kubectl apply can create them elsewhere
    ///
    /// The output leaves out what the cluster makes by itself, such as Pods of Deployments, and
    /// what it added to objects, such as their status. Secrets only with --secrets.
    Export {
        /// Also export Secrets. Keep the output as private as a password then
        #[arg(long)]
        secrets: bool,
        /// Print a JSON list instead of YAML
        #[arg(long)]
        json: bool,
    },
    /// Return to the state in a backup, or in a snapshot of the data directory
    ///
    /// The server must not run. The present state stays in the data directory with another name.
    Restore { path: PathBuf },
    /// Install a newer version, and return to the present one if it does not work
    ///
    /// Containers continue meanwhile. The files of the previous version stay for kbk rollback.
    Upgrade {
        /// A release archive, with SHA256SUMS and SHA256SUMS.minisig next to it
        ///
        /// Without it, the latest version comes from the source in the configuration.
        archive: Option<PathBuf>,
        /// Accept files without a signature
        #[arg(long)]
        allow_unsigned: bool,
        /// How many seconds the new version gets until everything works that worked before
        #[arg(long, value_name = "SECONDS", default_value_t = HEALTH_TIMEOUT)]
        health_timeout: u32,
    },
    /// Return to the version before the last upgrade
    Rollback {
        /// Return to the state before the upgrade if the previous version cannot read the present one
        #[arg(long)]
        discard_changes: bool,
    },
    /// Return to the previous version if the new one does not start. For the service.
    #[command(hide = true)]
    Guard,
    /// Manage the certificates of the cluster
    Cert {
        #[command(subcommand)]
        command: CertCommand,
    },
    /// Delete all containers, images, and data of kubelik on this machine
    Reset {
        /// Confirm the deletion, which cannot be undone
        #[arg(long)]
        yes: bool,
        /// Also delete the files of persistent volumes, which otherwise stay
        #[arg(long)]
        delete_volumes: bool,
        /// Delete nothing, and only look for what an earlier reset did not remove
        ///
        /// The exit code is 0 only if nothing is found.
        #[arg(long, conflicts_with_all = ["yes", "delete_volumes"])]
        verify: bool,
    },
    #[command(subcommand, hide = true)]
    Internal(Internal),
    /// Inspect or validate configuration
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the effective configuration as JSON
    Show {
        /// Include the source of each setting and the loaded config file
        #[arg(long)]
        sources: bool,
    },
    /// Validate the effective configuration
    Validate,
}

#[derive(Debug, Subcommand)]
enum CertCommand {
    /// Issue new certificates now, which otherwise happens a month before they expire
    ///
    /// A running server does this within seconds, and writes a new kubeconfig.
    Rotate {
        /// Also replace the certificate authority and the keys for tokens and Secrets
        ///
        /// All earlier kubeconfigs and tokens stop working, for example because somebody could
        /// have copied them. The server must not run.
        #[arg(long)]
        all: bool,
    },
}

#[derive(Debug, Args, Default)]
struct GlobalOverrides {
    /// Configuration file, JSON or YAML, or a directory with one (overrides KBK_CONFIG and discovery)
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Configuration profile: dev, home, or edge
    #[arg(long, global = true, value_enum)]
    profile: Option<Profile>,

    /// Run mode: rootless or rootful
    #[arg(long, global = true, value_enum)]
    mode: Option<Mode>,

    /// State directory (must be absolute)
    #[arg(long, global = true, value_name = "PATH")]
    data_dir: Option<PathBuf>,

    /// Log level: error, warn, info, debug, or trace
    #[arg(long, global = true, value_enum)]
    log_level: Option<LogLevel>,

    /// Form of log messages: text or json
    #[arg(long, global = true, value_enum)]
    log_format: Option<LogFormat>,

    /// Which requests are in the audit log: off, changes, or all
    #[arg(long, global = true, value_enum)]
    audit_log: Option<AuditLog>,

    /// API server bind address
    #[arg(long, global = true, value_name = "ADDRESS")]
    api_bind: Option<IpAddr>,

    /// API server port
    #[arg(long, global = true, value_name = "PORT")]
    api_port: Option<u16>,

    /// Datastore snapshot interval in minutes
    #[arg(long, global = true, value_name = "MINUTES")]
    snapshot_interval: Option<u32>,

    /// Number of datastore snapshots to retain
    #[arg(long, global = true, value_name = "COUNT")]
    snapshot_retention: Option<u32>,

    /// Run the DNS server of the cluster: true or false
    #[arg(long, global = true, value_name = "BOOL")]
    addon_dns: Option<bool>,

    /// Run an ingress controller at the ports 80 and 443: true or false
    #[arg(long, global = true, value_name = "BOOL")]
    addon_ingress: Option<bool>,

    /// Use this node for Services with the type LoadBalancer: true or false
    #[arg(long, global = true, value_name = "BOOL")]
    addon_load_balancer: Option<bool>,

    /// Create volumes in directories of this node by default: true or false
    #[arg(long, global = true, value_name = "BOOL")]
    addon_storage: Option<bool>,

    /// Where new versions come from: a URL or a directory
    #[arg(long, global = true, value_name = "URL")]
    update_source: Option<String>,

    /// Which versions to install: edge, stable, or lts
    #[arg(long, global = true, value_enum)]
    update_channel: Option<Channel>,

    /// The key of minisign that signs new versions
    #[arg(long, global = true, value_name = "KEY")]
    update_public_key: Option<String>,

    /// Install new versions without being asked: true or false
    #[arg(long, global = true, value_name = "BOOL")]
    update_automatic: Option<bool>,
}

impl From<GlobalOverrides> for ConfigOverrides {
    fn from(value: GlobalOverrides) -> Self {
        Self {
            config_path: value.config,
            profile: value.profile,
            mode: value.mode,
            data_dir: value.data_dir,
            log_level: value.log_level,
            log_format: value.log_format,
            audit_log: value.audit_log,
            api_bind_address: value.api_bind,
            api_port: value.api_port,
            snapshot_interval_minutes: value.snapshot_interval,
            snapshot_retention: value.snapshot_retention,
            addon_dns: value.addon_dns,
            addon_ingress: value.addon_ingress,
            addon_load_balancer: value.addon_load_balancer,
            addon_storage: value.addon_storage,
            update_source: value.update_source,
            update_channel: value.update_channel,
            update_public_key: value.update_public_key,
            update_automatic: value.update_automatic,
        }
    }
}

#[derive(Debug, Error)]
enum CliError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(
        "this deletes all containers and their data, images, certificates, and API objects in {}; \
         stop the server and repeat the command with --yes", .0.display()
    )]
    NotConfirmed(PathBuf),
    #[error(transparent)]
    Server(#[from] ServerError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Backup(#[from] BackupError),
    #[error(transparent)]
    Upgrade(#[from] UpgradeError),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShowOutput<'a> {
    config: &'a EffectiveConfig,
    config_file: Option<&'a Path>,
    sources: &'a BTreeMap<String, Source>,
}

/// Run the `kbk` command line with the provided arguments.
pub fn run<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            return ExitCode::from(code as u8);
        }
    };

    match execute(cli) {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "error: {error}");
            ExitCode::from(1)
        }
    }
}

fn execute(cli: Cli) -> Result<ExitCode, CliError> {
    match cli.command {
        Command::Version { json: false } => {
            write_stdout(format!("kbk {VERSION}\n").as_bytes())?;
        }
        Command::Version { json: true } => write_json(&Release::own())?,
        Command::Server if container::is_first() => {
            return Ok(container::run()?);
        }
        Command::Server => {
            let resolved = resolve(cli.overrides)?;
            server::run(&resolved)?;
        }
        Command::Status { json } => {
            let status = client::status(&resolve(cli.overrides)?.effective)?;
            if json {
                write_json(&status)?;
            } else {
                let text = client::describe(&status, OffsetDateTime::now_utc());
                write_stdout(text.as_bytes())?;
            }
            if !client::is_ok(&status) {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Doctor { json } => {
            let checks = doctor::examine(&resolve(cli.overrides)?.effective);
            if json {
                write_json(&checks)?;
            } else {
                write_stdout(doctor::describe(&checks).as_bytes())?;
            }
            if doctor::has_failed(&checks) {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Debug { path } => {
            let config = resolve(cli.overrides)?.effective;
            let path = debug::collect(&config, &path, OffsetDateTime::now_utc())?;
            let text = format!(
                "wrote {}; it contains names, addresses, and logs, so look at it before you share \
                 it\n",
                path.display()
            );
            write_stdout(text.as_bytes())?;
        }
        Command::Backup { path } => {
            let config = resolve(cli.overrides)?.effective;
            let now = OffsetDateTime::now_utc();
            if let Some(path) = backup::create(&config.data_dir, &path, now)? {
                let text = format!("saved the state of the cluster in {}\n", path.display());
                write_stdout(text.as_bytes())?;
            }
        }
        Command::Export { secrets, json } => {
            let config = resolve(cli.overrides)?.effective;
            let export = crate::export::export(&config, secrets)?;
            let mut note = format!(
                "kubelik {VERSION} exported these objects.\n\
                 Create them in another cluster with: kubectl apply -f FILE\n\
                 Custom resources can need a second kubectl apply, when their types are new."
            );
            if !export.secrets.is_empty() {
                let left = export.secrets.join(", ");
                note.push_str(&format!(
                    "\nSecrets are left out: {left}. kbk export --secrets includes them."
                ));
                eprintln!(
                    "left out {} Secrets; kbk export --secrets includes them",
                    export.secrets.len()
                );
            }
            if json {
                write_json(&crate::export::to_json(&export))?;
            } else {
                write_stdout(crate::export::to_yaml(&export, &note).as_bytes())?;
            }
        }
        Command::Restore { path } => {
            let config = resolve(cli.overrides)?.effective;
            let restored = backup::restore(&config.data_dir, &path, OffsetDateTime::now_utc())?;
            let mut text = match restored.description {
                Some(backup) => format!(
                    "restored the state of {} from kubelik {}\n",
                    backup.created_at, backup.kubelik_version
                ),
                None => "restored the datastore; certificates and keys are unchanged\n".to_owned(),
            };
            for path in restored.previous {
                let _ = writeln!(text, "the previous state is in {}", path.display());
            }
            if let Some(error) = restored.unsaved {
                let _ = writeln!(
                    text,
                    "warning: there is no snapshot of this state yet: {error}"
                );
            }
            write_stdout(text.as_bytes())?;
        }
        Command::Upgrade {
            archive,
            allow_unsigned,
            health_timeout,
        } => {
            let source = match archive {
                Some(path) => upgrade::Source::Archive(path),
                None => upgrade::Source::Channel,
            };
            let request = Request {
                source,
                allow_unsigned,
                health_timeout,
            };
            let outcome = upgrade::upgrade(&resolve(cli.overrides)?, &request, &mut print_step)?;
            let text = match outcome {
                Outcome::UpToDate => format!("kubelik {VERSION} is the latest version\n"),
                Outcome::Running(version) => format!("kubelik {version} works\n"),
                Outcome::Installed(version) => {
                    format!("kubelik {version} is installed; start the server again to use it\n")
                }
            };
            write_stdout(text.as_bytes())?;
        }
        Command::Rollback { discard_changes } => {
            let config = resolve(cli.overrides)?;
            let (version, is_running) =
                upgrade::rollback(&config, discard_changes, &mut print_step)?;
            let text = if is_running {
                format!("kubelik {version} works again\n")
            } else {
                format!("kubelik {version} is back; start the server to use it\n")
            };
            write_stdout(text.as_bytes())?;
        }
        Command::Guard => {
            if let Some(problem) = upgrade::guard(&resolve(cli.overrides)?.effective)? {
                let text = format!("the new version did not work: {problem}; {VERSION} is back\n");
                write_stdout(text.as_bytes())?;
            }
        }
        Command::Cert {
            command: CertCommand::Rotate { all },
        } => {
            let config = resolve(cli.overrides)?.effective;
            let text = match server::rotate_certificates(&config, all)? {
                Some(previous) => format!(
                    "the next start of the server creates a new certificate authority; \
                     the previous files are in {}\n",
                    previous.display()
                ),
                None => "the server issues new certificates within seconds, or when it starts\n"
                    .to_owned(),
            };
            write_stdout(text.as_bytes())?;
        }
        Command::Reset {
            yes,
            delete_volumes,
            verify,
        } => {
            let config = resolve(cli.overrides)?.effective;
            if verify {
                let found = server::residue(&config)?;
                if found.is_empty() {
                    let path = config.data_dir.display();
                    let text = format!("nothing of kubelik is left, also not in {path}\n");
                    write_stdout(text.as_bytes())?;
                    return Ok(ExitCode::SUCCESS);
                }
                for item in found {
                    write_stdout(format!("still exists: {item}\n").as_bytes())?;
                }
                return Ok(ExitCode::FAILURE);
            }
            if !yes {
                return Err(CliError::NotConfirmed(config.data_dir));
            }
            if !config.data_dir.exists() {
                let path = config.data_dir.display();
                write_stdout(format!("nothing to delete: {path} does not exist\n").as_bytes())?;
            }
            let volumes = config.data_dir.join(VOLUMES);
            for path in server::reset(&config, delete_volumes)? {
                let reason = if path == volumes {
                    "kept the files of persistent volumes"
                } else {
                    "kept, because it is not from kubelik"
                };
                write_stdout(format!("{reason}: {}\n", path.display()).as_bytes())?;
            }
        }
        Command::Internal(step) => namespace::run(step)?,
        Command::Config { command } => {
            let resolved = resolve(cli.overrides)?;
            match command {
                ConfigCommand::Show { sources } => {
                    if sources {
                        let output = ShowOutput {
                            config: &resolved.effective,
                            config_file: resolved.config_file.as_deref(),
                            sources: &resolved.sources,
                        };
                        write_json(&output)?;
                    } else {
                        write_json(&resolved.effective)?;
                    }
                }
                ConfigCommand::Validate => {
                    write_stdout(b"configuration is valid\n")?;
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Tell the user what happens at the moment.
fn print_step(step: &str) {
    let _ = write_stdout(format!("{step}\n").as_bytes());
}

/// Resolve the configuration, warning about variables that have no effect.
fn resolve(overrides: GlobalOverrides) -> Result<ResolvedConfig, ConfigError> {
    for key in unknown_environment_keys() {
        let _ = writeln!(
            std::io::stderr(),
            "warning: ignoring unknown environment variable {key:?}"
        );
    }
    resolve_config(&ConfigOverrides::from(overrides), &process_environment()?)
}

fn write_json<T: Serialize>(value: &T) -> Result<(), CliError> {
    let mut buffer = Vec::new();
    serde_json::to_writer_pretty(&mut buffer, value)?;
    buffer.push(b'\n');
    write_stdout(&buffer)?;
    Ok(())
}

fn write_stdout(bytes: &[u8]) -> std::io::Result<()> {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    lock.write_all(bytes)?;
    lock.flush()
}
