//! `kbk upgrade` and `kbk rollback`: replace the program without losing the cluster.
//!
//! The new program starts on trial. The previous one stays next to it, and returns if the new one
//! does not work: `kbk upgrade` waits for the result, the server gives up after a time limit, and
//! the service first runs [`guard`] of the previous program, which counts the starts. Any of them is
//! enough, so that an upgrade continues or ends when a part of it is interrupted.

mod fetch;
mod service;
mod source;
mod trial;

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::api::document::{items, text};
use crate::client;
use crate::config::{EffectiveConfig, ResolvedConfig};
use crate::datastore::{self, StoreError};
use crate::{KUBERNETES_VERSION, VERSION, files};
use service::Service;
pub(crate) use source::{Source, latest, public_key};
pub(crate) use trial::{Trial, UPDATES, Updates, check_regularly, describe, save_state};

const FORMAT: u32 = 1;
const STATE: &str = "upgrade.json";
/// How often the new program can start before the previous one returns. The service gives up after
/// five starts.
const MAX_STARTS: u32 = 3;
/// How long the new server can take until everything works. It may have to download images.
pub const HEALTH_TIMEOUT: u32 = 600;
/// How long the server itself has to notice a problem before `kbk upgrade` takes over.
const MARGIN: Duration = Duration::from_secs(300);
/// How long a server can take to answer, for example after a rollback.
const START_TIMEOUT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(1);

/// What a program is and which data it can read. `kbk version --json` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub version: String,
    pub kubernetes_version: String,
    pub datastore_schema: i64,
}

impl Release {
    /// This program.
    pub fn own() -> Self {
        Self {
            version: VERSION.to_owned(),
            kubernetes_version: KUBERNETES_VERSION.to_owned(),
            datastore_schema: datastore::SCHEMA_VERSION,
        }
    }

    /// Ask another program.
    fn of(program: &Path) -> Result<Self, UpgradeError> {
        let output = run(program, &["version", "--json"])?;
        serde_json::from_slice(&output).map_err(|error| UpgradeError::Program(error.to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Phase {
    /// The new program has to show that it works.
    Trial,
    Confirmed,
    /// The previous program is about to return.
    Reverting,
    Reverted,
}

/// The last upgrade. Both versions read this file, so that fields can only be added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Upgrade {
    format_version: u32,
    phase: Phase,
    from: Release,
    to: Release,
    /// Where the program is. The previous one has the same path with another ending.
    program: PathBuf,
    /// The state of the datastore before the upgrade.
    snapshot: PathBuf,
    /// The parts of the server and add-ons that worked before.
    required: Vec<String>,
    health_timeout_seconds: u32,
    /// How often the new program was started.
    #[serde(default)]
    starts: u32,
    /// Whether the snapshot has the last state of the previous server, and not one from before
    /// `kbk upgrade`.
    #[serde(default)]
    has_last_state: bool,
    /// Why the previous program returns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    problem: Option<String>,
}

#[derive(Debug, Error)]
pub enum UpgradeError {
    #[error("{0} does not contain the state of kubelik; --mode and --data-dir select another one")]
    NoData(PathBuf),
    #[error("another upgrade or rollback runs at the moment")]
    Busy,
    #[error(
        "the upgrade to {0} is not complete; wait until the server confirms it, or run kbk rollback"
    )]
    Unfinished(String),
    #[error("this is the previous version; run {0} instead")]
    IsPrevious(PathBuf),
    #[error("kubelik {version} cannot use the present configuration: {problem}")]
    Configuration { version: String, problem: String },
    #[error(
        "the server runs but does not answer, so that nothing can show later whether the new \
         version works; restart it, or stop it before the upgrade"
    )]
    NoAnswer,
    #[error("kubelik {to} cannot replace {from}: {reason}")]
    Step {
        from: String,
        to: String,
        reason: String,
    },
    #[error("{0}")]
    Archive(String),
    #[error("cannot verify the release: {0}")]
    Signature(String),
    #[error("cannot get {url}: {reason}")]
    Fetch { url: String, reason: String },
    #[error("the new program does not work: {0}")]
    Program(String),
    #[error("{0}")]
    Service(String),
    #[error("kubelik {to} did not work, and {from} runs again: {problem}")]
    Reverted {
        from: String,
        to: String,
        problem: String,
    },
    #[error("there is no previous version")]
    NothingToReturnTo,
    #[error(
        "kubelik {version} cannot read the present state; --discard-changes returns to the state \
         before the upgrade, and all later changes of API objects are lost"
    )]
    NeedsSnapshot { version: String },
    #[error("kubelik {0} is back, but does not answer; see the log of the service")]
    NotRunning(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> UpgradeError {
    let path = path.to_path_buf();
    move |source| UpgradeError::Io { path, source }
}

/// What the user asks for.
#[derive(Debug, Clone)]
pub struct Request {
    pub source: Source,
    pub allow_unsigned: bool,
    pub health_timeout: u32,
}

fn with_ending(program: &Path, ending: &str) -> PathBuf {
    let mut path = program.as_os_str().to_owned();
    path.push(ending);
    path.into()
}

fn previous(program: &Path) -> PathBuf {
    with_ending(program, ".previous")
}

fn next(program: &Path) -> PathBuf {
    with_ending(program, ".next")
}

impl Upgrade {
    fn read(data_dir: &Path) -> Result<Option<Self>, UpgradeError> {
        let path = data_dir.join(STATE);
        let contents = match fs::read(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result.map_err(io_error(&path))?,
        };
        let upgrade: Self =
            serde_json::from_slice(&contents).map_err(|error| io_error(&path)(error.into()))?;
        if upgrade.format_version != FORMAT {
            let message = format!("the format {} is not supported", upgrade.format_version);
            return Err(io_error(&path)(io::Error::other(message)));
        }
        Ok(Some(upgrade))
    }

    fn write(&self, data_dir: &Path) -> Result<(), UpgradeError> {
        let path = data_dir.join(STATE);
        let contents =
            serde_json::to_vec_pretty(self).map_err(|error| io_error(&path)(error.into()))?;
        files::write_atomically(&path, &contents, 0o600).map_err(io_error(&path))
    }

    fn problem(&self) -> String {
        let problem = self.problem.clone();
        problem.unwrap_or_else(|| "the reason is unknown".to_owned())
    }
}

/// Only one upgrade or rollback can run at the same time.
fn lock(data_dir: &Path) -> Result<File, UpgradeError> {
    datastore::lock(&data_dir.join("upgrade")).map_err(|error| match error {
        StoreError::InUse(_) => UpgradeError::Busy,
        error => error.into(),
    })
}

/// Whether one version can follow another.
fn check_step(from: &Release, to: &Release) -> Result<(), UpgradeError> {
    let refuse = |reason: &str| UpgradeError::Step {
        from: from.version.clone(),
        to: to.version.clone(),
        reason: reason.to_owned(),
    };
    let parse = |version: &str| {
        Version::parse(version).map_err(|error| refuse(&format!("{version:?}: {error}")))
    };
    let (old, new) = (parse(&from.version)?, parse(&to.version)?);
    if new.cmp_precedence(&old).is_eq() {
        return Err(refuse("it is the same version"));
    }
    if new < old {
        return Err(refuse(
            "it is older; kbk rollback returns to the version before the last upgrade",
        ));
    }
    let (old, new) = (
        parse(&from.kubernetes_version)?,
        parse(&to.kubernetes_version)?,
    );
    if (new.major, new.minor) < (old.major, old.minor)
        || to.datastore_schema < from.datastore_schema
    {
        return Err(refuse("it cannot read the state of the cluster"));
    }
    if new.major != old.major || new.minor > old.minor + 1 {
        return Err(refuse(&format!(
            "it skips a minor version of Kubernetes, from {}.{} to {}.{}; upgrade to a version \
             in between first",
            old.major, old.minor, new.major, new.minor
        )));
    }
    Ok(())
}

/// Run a program and return its output.
fn run(program: &Path, arguments: &[&str]) -> Result<Vec<u8>, UpgradeError> {
    let output = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| UpgradeError::Program(error.to_string()))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(UpgradeError::Program(message.trim().to_owned()));
    }
    Ok(output.stdout)
}

/// The arguments with which another program finds the same configuration.
fn configuration(config: &ResolvedConfig) -> Vec<String> {
    let effective = &config.effective;
    let mode = match effective.mode {
        crate::config::Mode::Rootful => "rootful",
        crate::config::Mode::Rootless => "rootless",
    };
    let data_dir = effective.data_dir.to_string_lossy().into_owned();
    let mut arguments = vec!["--mode".to_owned(), mode.to_owned()];
    arguments.extend(["--data-dir".to_owned(), data_dir]);
    if let Some(path) = &config.config_file {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.clone());
        arguments.extend(["--config".to_owned(), path.to_string_lossy().into_owned()]);
    }
    arguments
}

/// The names of the parts that work before an upgrade.
fn working_parts(
    config: &EffectiveConfig,
    is_service: bool,
    report: &mut dyn FnMut(&str),
) -> Result<Vec<String>, UpgradeError> {
    let start = Instant::now();
    let mut is_reported = false;
    loop {
        let status = client::status(config).ok();
        if status.is_none() && !is_service {
            return Ok(Vec::new());
        }
        let is_over = start.elapsed() >= START_TIMEOUT;
        let waits_for = match &status {
            Some(status) => parts(status, "starting"),
            None => vec!["the server".to_owned()],
        };
        if let Some(status) = status
            && (waits_for.is_empty() || is_over)
        {
            return Ok(parts(&status, "ok"));
        }
        if is_over {
            return Err(UpgradeError::NoAnswer);
        }
        if !is_reported {
            report(&format!("waiting for {}", waits_for.join(", ")));
            is_reported = true;
        }
        sleep(POLL);
    }
}

/// The names of the parts in a state. The part about versions does not count, because it waits for
/// the end of the trial.
fn parts(status: &Value, state: &str) -> Vec<String> {
    let parts = items(&status["components"]).iter();
    parts
        .chain(items(&status["addons"]))
        .filter(|part| part["state"] == state)
        .map(|part| text(part, &["name"]).to_owned())
        .filter(|name| name != UPDATES)
        .collect()
}

/// What an upgrade did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The source has nothing newer than this program.
    UpToDate,
    /// The new version works.
    Running(String),
    /// The new version starts together with the server.
    Installed(String),
}

/// Replace this program with another version.
pub fn upgrade(
    config: &ResolvedConfig,
    request: &Request,
    report: &mut dyn FnMut(&str),
) -> Result<Outcome, UpgradeError> {
    let data_dir = &config.effective.data_dir;
    let database = data_dir.join("kubelik.db");
    if !database.exists() {
        return Err(UpgradeError::NoData(data_dir.clone()));
    }
    let _lock = lock(data_dir)?;
    let program = own_program()?;
    let from = Release::own();
    if let Some(earlier) = Upgrade::read(data_dir)? {
        // Otherwise the last working version would be lost.
        let old = previous(&earlier.program);
        if program == old {
            return Err(UpgradeError::IsPrevious(earlier.program));
        }
        let is_installed = !next(&earlier.program).exists() && old.exists();
        let is_on_trial = earlier.phase == Phase::Trial && is_installed;
        if is_on_trial || earlier.phase == Phase::Reverting {
            return Err(UpgradeError::Unfinished(earlier.to.version));
        }
    }
    let service = Service::find(&program, &database)?;
    if let Some(service) = &service
        && !service.has_guard(&program)
    {
        report(&format!(
            "the service does not run {} before each start, so that only this command and the new \
             server can notice problems; install.sh of a release writes a new unit",
            previous(&program).display()
        ));
    }

    let new = next(&program);
    let prepared = prepare(config, request, &from, &new, report);
    if prepared.is_err() {
        let _ = fs::remove_file(&new);
    }
    let Some(to) = prepared? else {
        return Ok(Outcome::UpToDate);
    };
    let version = to.version.clone();

    let required = working_parts(&config.effective, service.is_some(), report);
    let required = required.inspect_err(|_| drop(fs::remove_file(&new)))?;
    let snapshots = data_dir.join("snapshots");
    let snapshot = snapshots.join(format!("before-{version}.db"));
    report("saving the state of the cluster");
    let saved = files::create_private_directory(&snapshots)
        .map_err(io_error(&snapshots))
        .and_then(|()| refresh(data_dir, &snapshot))
        .and_then(|()| copy_program(&program, &previous(&program)));
    if let Err(error) = saved {
        let _ = fs::remove_file(&new);
        return Err(error);
    }
    let state = Upgrade {
        format_version: FORMAT,
        phase: Phase::Trial,
        required,
        health_timeout_seconds: request.health_timeout,
        program: program.clone(),
        snapshot,
        starts: 0,
        has_last_state: false,
        problem: None,
        from,
        to,
    };
    state.write(data_dir)?;
    files::rename(&new, &program).map_err(io_error(&program))?;
    remove_snapshots(&snapshots, &state.snapshot)?;

    let Some(service) = service else {
        return Ok(Outcome::Installed(version));
    };
    report(&format!("starting kubelik {version}"));
    service.restart()?;
    wait(config, &service, &state, report)?;
    Ok(Outcome::Running(version))
}

/// Put a verified program of another version at `new`. Returns `None` if there is no newer one.
fn prepare(
    config: &ResolvedConfig,
    request: &Request,
    from: &Release,
    new: &Path,
    report: &mut dyn FnMut(&str),
) -> Result<Option<Release>, UpgradeError> {
    let staging = config.effective.data_dir.join("upgrade");
    files::remove_tree(&staging).map_err(io_error(&staging))?;
    let result = source::obtain(config, request, &staging, new, report);
    files::remove_tree(&staging).map_err(io_error(&staging))?;
    let Some(obtained) = result? else {
        return Ok(None);
    };
    let to = Release::of(new)?;
    if let Some(expected) = obtained.version.map(|version| version.to_string())
        && expected != to.version
    {
        let message = format!("the release {expected} contains the version {}", to.version);
        return Err(UpgradeError::Archive(message));
    }
    check_step(from, &to)?;
    // An option can be gone, for example.
    check_configuration(config, new, &to)?;
    Ok(Some(to))
}

/// Let another program check the present configuration.
fn check_configuration(
    config: &ResolvedConfig,
    program: &Path,
    release: &Release,
) -> Result<(), UpgradeError> {
    let arguments = configuration(config);
    let arguments = arguments.iter().map(String::as_str);
    let arguments: Vec<_> = ["config", "validate"]
        .into_iter()
        .chain(arguments)
        .collect();
    run(program, &arguments).map(drop).map_err(|error| {
        let problem = match error {
            UpgradeError::Program(problem) => problem,
            other => other.to_string(),
        };
        UpgradeError::Configuration {
            version: release.version.clone(),
            problem,
        }
    })
}

/// The path of this program, which must be a name that others can replace.
fn own_program() -> Result<PathBuf, UpgradeError> {
    let link = Path::new("/proc/self/exe");
    let path = fs::read_link(link).map_err(io_error(link))?;
    if !path.is_file() {
        return Err(UpgradeError::Service(format!(
            "{} is no longer the file of this program; start kbk again",
            path.display()
        )));
    }
    Ok(path)
}

fn copy_program(from: &Path, to: &Path) -> Result<(), UpgradeError> {
    let partial = with_ending(to, ".partial");
    // Removing it first also works if it is a link, and if it runs.
    datastore::remove_if_exists(&partial)?;
    fs::copy(from, &partial)
        .and_then(|_| files::sync(&partial))
        .and_then(|()| files::rename(&partial, to))
        .inspect_err(|_| drop(fs::remove_file(&partial)))
        .map_err(io_error(to))
}

/// Remove what earlier upgrades saved.
fn remove_snapshots(directory: &Path, except: &Path) -> Result<(), UpgradeError> {
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let is_old = entry.file_name().to_string_lossy().starts_with("before-");
        if is_old && entry.path() != except {
            datastore::remove_if_exists(&entry.path())?;
        }
    }
    Ok(())
}

/// Wait until the new version is confirmed, or return to the previous one.
fn wait(
    config: &ResolvedConfig,
    service: &Service,
    started: &Upgrade,
    report: &mut dyn FnMut(&str),
) -> Result<(), UpgradeError> {
    let data_dir = &config.effective.data_dir;
    let limit = Duration::from_secs(started.health_timeout_seconds.into()) + MARGIN;
    let start = Instant::now();
    let is_over = |state: &Upgrade| matches!(state.phase, Phase::Confirmed | Phase::Reverted);
    let mut state;
    loop {
        sleep(POLL);
        state = Upgrade::read(data_dir)?.ok_or(UpgradeError::NothingToReturnTo)?;
        if is_over(&state) {
            break;
        }
        // Without the guard, or if it does not work either.
        let has_failed = service.has_failed();
        if has_failed || start.elapsed() > limit {
            let problem = state.problem.clone().unwrap_or_else(|| {
                let reason = if has_failed {
                    "the service does not start"
                } else {
                    "the server does not become ready"
                };
                reason.to_owned()
            });
            report(&format!("returning to kubelik {}", state.from.version));
            service.stop()?;
            let result = Upgrade::read(data_dir).and_then(|state| {
                let mut state = state.ok_or(UpgradeError::NothingToReturnTo)?;
                if !is_over(&state) {
                    revert(data_dir, &mut state, problem)?;
                }
                Ok(state)
            });
            // Even a version with problems is better than none.
            service.start()?;
            state = result?;
            break;
        }
    }
    if state.phase == Phase::Confirmed {
        return Ok(());
    }
    wait_for_server(&config.effective, &state.from.version)?;
    Err(UpgradeError::Reverted {
        problem: state.problem(),
        from: state.from.version,
        to: state.to.version,
    })
}

fn wait_for_server(config: &EffectiveConfig, version: &str) -> Result<(), UpgradeError> {
    let start = Instant::now();
    while start.elapsed() < START_TIMEOUT {
        if client::status(config).is_ok_and(|status| status["version"] == version) {
            return Ok(());
        }
        sleep(POLL);
    }
    Err(UpgradeError::NotRunning(version.to_owned()))
}

/// Let the previous program return. The server must not run. This can be repeated after an
/// interruption, and the program changes last.
fn revert(data_dir: &Path, state: &mut Upgrade, problem: String) -> Result<(), UpgradeError> {
    if state.phase != Phase::Reverting {
        state.phase = Phase::Reverting;
        state.problem = Some(problem);
        state.write(data_dir)?;
    }
    let old = previous(&state.program);
    if old.exists() {
        if needs_snapshot(data_dir, state) {
            let database = data_dir.join("kubelik.db");
            let _lock = datastore::lock(&database)?;
            let snapshots = datastore::Snapshots::new(data_dir.join("snapshots"));
            datastore::replace(&state.snapshot, &database, None, snapshots.highest()?)?;
        }
        files::rename(&old, &state.program).map_err(io_error(&state.program))?;
    }
    datastore::remove_if_exists(&next(&state.program))?;
    state.phase = Phase::Reverted;
    state.write(data_dir)
}

/// Whether the previous program cannot read the present datastore.
fn needs_snapshot(data_dir: &Path, state: &Upgrade) -> bool {
    match datastore::schema(&data_dir.join("kubelik.db")) {
        Ok(schema) => schema > state.from.datastore_schema,
        // The previous program repairs this itself, but not from snapshots of the new one.
        Err(_) => state.to.datastore_schema > state.from.datastore_schema,
    }
}

/// Return to the version before the last upgrade. Returns this version, and whether it runs.
pub fn rollback(
    config: &ResolvedConfig,
    discard_changes: bool,
    report: &mut dyn FnMut(&str),
) -> Result<(String, bool), UpgradeError> {
    let data_dir = &config.effective.data_dir;
    let database = data_dir.join("kubelik.db");
    if !database.exists() {
        return Err(UpgradeError::NoData(data_dir.clone()));
    }
    let _lock = lock(data_dir)?;
    let mut state = Upgrade::read(data_dir)?.ok_or(UpgradeError::NothingToReturnTo)?;
    // An interrupted upgrade can already have replaced it.
    let is_previous = Release::of(&previous(&state.program)).is_ok_and(|found| found == state.from);
    if state.phase == Phase::Reverted || !is_previous {
        return Err(UpgradeError::NothingToReturnTo);
    }
    let from = state.from.version.clone();
    if !discard_changes && needs_snapshot(data_dir, &state) {
        return Err(UpgradeError::NeedsSnapshot { version: from });
    }
    check_configuration(config, &previous(&state.program), &state.from)?;
    let service = Service::find(&state.program, &database)?;
    report(&format!("returning to kubelik {from}"));
    if let Some(service) = &service {
        service.stop()?;
    }
    let result = (|| {
        // Without the service, somebody else can have started the server.
        drop(datastore::lock(&database)?);
        // Until now, the service could change something as well.
        state = Upgrade::read(data_dir)?.ok_or(UpgradeError::NothingToReturnTo)?;
        if state.phase == Phase::Reverted {
            return Ok(());
        }
        if !discard_changes && needs_snapshot(data_dir, &state) {
            let version = from.clone();
            return Err(UpgradeError::NeedsSnapshot { version });
        }
        revert(data_dir, &mut state, "somebody ran kbk rollback".to_owned())
    })();
    let Some(service) = service else {
        return result.map(|()| (from, false));
    };
    service.start()?;
    result?;
    wait_for_server(&config.effective, &from)?;
    Ok((from, true))
}

/// Return to this program if the new one does not work. The service runs this before each start, with
/// the previous program, because the new one can be broken in any way.
pub fn guard(config: &EffectiveConfig) -> Result<Option<String>, UpgradeError> {
    let data_dir = &config.data_dir;
    let Some(mut state) = Upgrade::read(data_dir)? else {
        return Ok(None);
    };
    if own_program()? != previous(&state.program) || state.from.version != VERSION {
        return Ok(None);
    }
    match state.phase {
        Phase::Trial => {}
        Phase::Reverting => {
            let problem = state.problem();
            revert(data_dir, &mut state, problem.clone())?;
            return Ok(Some(problem));
        }
        Phase::Confirmed | Phase::Reverted => return Ok(None),
    }
    // The new program is not in its place yet, and the present one takes care of it.
    if next(&state.program).exists() {
        return Ok(None);
    }
    let problem = state
        .problem
        .clone()
        .or_else(|| (state.starts >= MAX_STARTS).then(|| format!("it ended {MAX_STARTS} times")));
    if let Some(problem) = problem {
        revert(data_dir, &mut state, problem.clone())?;
        return Ok(Some(problem));
    }
    // This comes first, so that the start counts even if the rest does not work.
    state.starts += 1;
    state.write(data_dir)?;
    keep_last_state(data_dir, &mut state)?;
    Ok(None)
}

/// Whether an upgrade or a rollback has begun, but not ended.
pub(crate) fn is_unfinished(data_dir: &Path) -> bool {
    let state = Upgrade::read(data_dir).ok().flatten();
    state.is_some_and(|state| matches!(state.phase, Phase::Trial | Phase::Reverting))
}

/// Replace the snapshot when the new version starts for the first time, because the previous server
/// could change something until now. The server must not run.
fn keep_last_state(data_dir: &Path, state: &mut Upgrade) -> Result<(), UpgradeError> {
    let schema = datastore::schema(&data_dir.join("kubelik.db"))?;
    // If this failed before, the new version can already have changed the datastore.
    if state.has_last_state || schema > state.from.datastore_schema {
        return Ok(());
    }
    refresh(data_dir, &state.snapshot)?;
    state.has_last_state = true;
    state.write(data_dir)
}

/// Replace the snapshot with one of the present state.
fn refresh(data_dir: &Path, snapshot: &Path) -> Result<(), UpgradeError> {
    let new = with_ending(snapshot, ".new");
    datastore::remove_if_exists(&new)?;
    datastore::copy(&data_dir.join("kubelik.db"), &new)?;
    files::rename(&new, snapshot).map_err(io_error(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str, kubernetes: &str, schema: i64) -> Release {
        Release {
            version: version.to_owned(),
            kubernetes_version: kubernetes.to_owned(),
            datastore_schema: schema,
        }
    }

    #[test]
    fn versions_follow_each_other() {
        let from = release("0.2.0", "1.37.4", 3);
        for (to, problem) in [
            (release("0.2.1", "1.37.5", 3), ""),
            (release("0.3.0", "1.38.0", 4), ""),
            (release("0.3.0-rc.1", "1.37.4", 3), ""),
            (release("0.2.0", "1.37.4", 3), "same version"),
            (release("0.2.0+build", "1.37.4", 3), "same version"),
            (release("0.2.0-rc.1", "1.37.4", 3), "older"),
            (release("0.10.0", "1.39.0", 4), "skips a minor version"),
            (release("0.3.0", "1.36.9", 3), "cannot read"),
            (release("0.3.0", "1.37.4", 2), "cannot read"),
            (release("new", "1.37.4", 3), "\"new\""),
        ] {
            let result = check_step(&from, &to).map_err(|error| error.to_string());
            match result {
                Ok(()) => assert_eq!(problem, "", "{to:?}"),
                Err(error) => {
                    assert!(!problem.is_empty() && error.contains(problem), "{error}");
                }
            }
        }
    }

    struct Fixture {
        directory: tempfile::TempDir,
        state: Upgrade,
    }

    impl Fixture {
        /// The state after the start of an upgrade.
        fn new(schema: i64) -> Self {
            let directory = tempfile::tempdir().expect("create temp directory");
            let program = directory.path().join("kbk");
            fs::write(&program, "new").expect("write");
            fs::write(previous(&program), "old").expect("write");
            let database = directory.path().join("kubelik.db");
            let store = datastore::Store::open(&database).expect("open");
            let snapshots = directory.path().join("snapshots");
            fs::create_dir(&snapshots).expect("create");
            let snapshot = snapshots.join("before-9.0.0.db");
            store.snapshot(&snapshot).expect("snapshot");
            let key = datastore::ResourceKey::new("", "pods", "a", "late");
            store.create(&key, Value::Null).expect("create");
            drop(store);
            let connection = rusqlite::Connection::open(&database).expect("open");
            connection
                .pragma_update(None, "user_version", schema)
                .expect("change the version");
            let state = Upgrade {
                format_version: FORMAT,
                phase: Phase::Trial,
                from: Release::own(),
                to: release("9.0.0", KUBERNETES_VERSION, schema),
                program,
                snapshot,
                required: Vec::new(),
                health_timeout_seconds: 1,
                starts: 0,
                has_last_state: false,
                problem: None,
            };
            Self { directory, state }
        }

        fn has_change(&self) -> bool {
            let database = self.directory.path().join("kubelik.db");
            let store = datastore::Store::open(&database).expect("open");
            let key = datastore::ResourceKey::new("", "pods", "a", "late");
            store.get(&key).expect("get").is_some()
        }

        fn revert(&mut self) {
            let directory = self.directory.path();
            revert(directory, &mut self.state, "broken".to_owned()).expect("revert");
            let program = fs::read_to_string(&self.state.program).expect("read");
            assert_eq!(program, "old");
            assert!(!previous(&self.state.program).exists());
            let state = Upgrade::read(directory).expect("read").expect("state");
            assert_eq!(state.phase, Phase::Reverted);
            assert_eq!(state.problem.as_deref(), Some("broken"));
        }
    }

    #[test]
    fn changes_stay_if_the_previous_program_can_read_them() {
        let mut fixture = Fixture::new(datastore::SCHEMA_VERSION);
        fixture.revert();
        assert!(fixture.has_change());
    }

    #[test]
    fn a_newer_datastore_is_replaced_with_the_snapshot() {
        let mut fixture = Fixture::new(datastore::SCHEMA_VERSION + 1);
        fixture.revert();
        assert!(!fixture.has_change());
    }

    #[test]
    fn the_snapshot_is_one_that_the_previous_program_can_read() {
        for (newer, is_saved) in [(0, true), (1, false)] {
            let mut fixture = Fixture::new(datastore::SCHEMA_VERSION + newer);
            let directory = fixture.directory.path();
            let result = keep_last_state(directory, &mut fixture.state);
            result.expect("save the state");
            assert_eq!(fixture.state.has_last_state, is_saved);
            let snapshot = datastore::Store::open(&fixture.state.snapshot).expect("open");
            let key = datastore::ResourceKey::new("", "pods", "a", "late");
            assert_eq!(snapshot.get(&key).expect("get").is_some(), is_saved);
        }
    }

    #[test]
    fn an_interrupted_rollback_continues() {
        let mut fixture = Fixture::new(datastore::SCHEMA_VERSION);
        fixture.state.phase = Phase::Reverting;
        fixture.state.problem = Some("broken".to_owned());
        // The program already changed, but not the state.
        fs::rename(previous(&fixture.state.program), &fixture.state.program).expect("rename");
        fixture.revert();
        assert!(fixture.has_change());
    }

    #[test]
    fn only_working_parts_are_required() {
        let status = serde_json::json!({
            "components": [{"name": "node", "state": "ok"}, {"name": "metrics", "state": "failed"}],
            "addons": [{"name": "dns", "state": "ok"}, {"name": "ingress", "state": "disabled"}],
        });
        assert_eq!(parts(&status, "ok"), ["node", "dns"]);
    }
}
