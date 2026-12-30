//! What the server does for upgrades: it shows that it works, and looks for new versions.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::process::Command;
use tokio::time::sleep;
use tracing::{error, info, warn};

use super::{
    Phase, STATE, Upgrade, configuration, keep_last_state, latest, lock, next, parts, previous,
    public_key,
};
use crate::VERSION;
use crate::addons::State;
use crate::api::document::{items, text};
use crate::config::ResolvedConfig;
use crate::datastore;

const INTERVAL: Duration = Duration::from_secs(2);
/// How long everything has to work without interruption.
const STABLE: Duration = Duration::from_secs(10);
/// When the server looks for new versions for the first time, and then regularly.
const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK: Duration = Duration::from_hours(24);
const CHECK_AFTER_ERROR: Duration = Duration::from_hours(1);
/// The part of the status that is about versions.
pub(crate) const UPDATES: &str = "updates";
/// The service that installs a new version, which must not end together with the server.
const UNIT: &str = "kubelik-upgrade";

/// A new version that has to show that it works.
pub(crate) struct Trial {
    data_dir: PathBuf,
    state: Upgrade,
}

/// Save the state of the previous server before this version changes it for the first time. The
/// service already did this if it runs the previous program before each start.
pub(crate) fn save_state(data_dir: &Path) {
    // An interrupted download can have left it.
    let staging = data_dir.join("upgrade");
    if staging.exists()
        && let Ok(_lock) = lock(data_dir)
        && let Err(error) = crate::files::remove_tree(&staging)
    {
        warn!("cannot remove {}: {error}", staging.display());
    }
    let Ok(Some(mut state)) = Upgrade::read(data_dir) else {
        return;
    };
    if state.phase != Phase::Trial || state.to.version != VERSION || state.has_last_state {
        return;
    }
    // Another server can still run.
    let Ok(_lock) = datastore::lock(&data_dir.join("kubelik.db")) else {
        return;
    };
    if let Err(error) = keep_last_state(data_dir, &mut state) {
        warn!("cannot save the state before the upgrade again: {error}");
    }
}

impl Trial {
    /// Look at the last upgrade when the server starts. `None` if there is nothing to show.
    pub(crate) fn begin(data_dir: &Path) -> Option<Self> {
        let state = match Upgrade::read(data_dir) {
            Ok(state) => state?,
            Err(error) => {
                error!("cannot read the state of the last upgrade: {error}");
                return None;
            }
        };
        let (is_new, is_old) = (state.to.version == VERSION, state.from.version == VERSION);
        let result = match state.phase {
            Phase::Trial if is_new => {
                info!(
                    "kubelik {VERSION} is on trial; {} returns if it does not work",
                    state.from.version
                );
                return Some(Self {
                    data_dir: data_dir.to_path_buf(),
                    state,
                });
            }
            Phase::Trial if is_old && next(&state.program).exists() => abandon(data_dir, state),
            Phase::Reverting if is_old => {
                let mut state = state;
                state.phase = Phase::Reverted;
                state.write(data_dir)
            }
            Phase::Reverting if is_new && previous(&state.program).exists() => {
                error!(
                    "kubelik {VERSION} did not work, but {} cannot return; run kbk rollback to try \
                     it again, and see its message",
                    state.from.version
                );
                Ok(())
            }
            Phase::Confirmed if is_new => Ok(()),
            Phase::Reverted if is_old => Ok(()),
            // Somebody installed another version without this module.
            _ => datastore::remove_if_exists(&data_dir.join(STATE)).map_err(Into::into),
        };
        if let Err(error) = result {
            error!("cannot complete the last upgrade: {error}");
        }
        None
    }

    /// Confirm the upgrade when everything works that worked before. Returns the problem if this
    /// takes too long, and nothing otherwise.
    pub(crate) async fn watch<F: Future<Output = Option<Value>>>(
        mut self,
        status: impl Fn() -> F,
    ) -> String {
        let start = Instant::now();
        let limit = Duration::from_secs(self.state.health_timeout_seconds.into());
        let mut works_since = None;
        loop {
            sleep(INTERVAL).await;
            let problems = match status().await {
                Some(status) => problems(&status, &self.state.required),
                None => vec!["the server does not know its status".to_owned()],
            };
            if problems.is_empty() {
                let since = works_since.get_or_insert_with(Instant::now);
                if since.elapsed() < STABLE {
                    continue;
                }
                self.state.phase = Phase::Confirmed;
                self.state.problem = None;
                match self.state.write(&self.data_dir) {
                    Ok(()) => {
                        info!("kubelik {VERSION} works; the upgrade is complete");
                        return std::future::pending().await;
                    }
                    Err(error) => warn!("cannot confirm the upgrade: {error}"),
                }
            } else {
                works_since = None;
            }
            if start.elapsed() >= limit {
                let problem = if problems.is_empty() {
                    "the upgrade cannot be confirmed".to_owned()
                } else {
                    let limit = limit.as_secs();
                    format!("after {limit} seconds, {}", problems.join(", "))
                };
                self.state.phase = Phase::Trial;
                self.state.problem = Some(problem.clone());
                if let Err(error) = self.state.write(&self.data_dir) {
                    error!("cannot store why the upgrade fails: {error}");
                }
                return problem;
            }
        }
    }
}

/// Forget an upgrade that ended before the new program was in its place. It can be tried again.
fn abandon(data_dir: &Path, state: Upgrade) -> Result<(), super::UpgradeError> {
    // Unless it is still running, and this server ended for another reason.
    let Ok(_lock) = lock(data_dir) else {
        return Ok(());
    };
    warn!("the upgrade to {} was interrupted", state.to.version);
    datastore::remove_if_exists(&previous(&state.program))?;
    datastore::remove_if_exists(&next(&state.program))?;
    Ok(datastore::remove_if_exists(&data_dir.join(STATE))?)
}

/// Describe the parts that should work but do not. The new version can have fewer parts.
fn problems(status: &Value, required: &[String]) -> Vec<String> {
    let working = parts(status, "ok");
    items(&status["components"])
        .iter()
        .chain(items(&status["addons"]))
        .filter(|part| {
            let name = text(part, &["name"]);
            name != UPDATES
                && required.iter().any(|required| required == name)
                && !working.iter().any(|working| working == name)
        })
        .map(|part| {
            let (name, state) = (text(part, &["name"]), text(part, &["state"]));
            match text(part, &["message"]) {
                "" => format!("{name} is {state}"),
                message => format!("{name} is {state} ({message})"),
            }
        })
        .collect()
}

/// What the server found in the update source.
#[derive(Debug, Default)]
pub(crate) struct Updates(Mutex<Option<Result<String, String>>>);

impl Updates {
    fn set(&self, state: Option<Result<String, String>>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }

    fn get(&self) -> Option<Result<String, String>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Describe the last upgrade and new versions, for the status.
pub(crate) fn describe(data_dir: &Path, updates: &Updates, has_source: bool) -> (State, String) {
    let found = updates.get();
    let last = match Upgrade::read(data_dir) {
        Ok(last) => last,
        Err(error) => return (State::Failed, error.to_string()),
    };
    let last = last.and_then(|state| {
        let (from, to) = (&state.from.version, &state.to.version);
        match state.phase {
            Phase::Trial if to == VERSION => {
                Some((State::Starting, format!("on trial after {from}")))
            }
            Phase::Reverting if to == VERSION => {
                let problem = state.problem();
                Some((State::Failed, format!("cannot return to {from}: {problem}")))
            }
            Phase::Reverted => {
                let problem = state.problem();
                Some((State::Ok, format!("returned from {to}: {problem}")))
            }
            _ => None,
        }
    });
    let new = match found {
        Some(Ok(version)) => Some(format!("{version} is available")),
        Some(Err(problem)) => Some(problem),
        None => None,
    };
    match (last, new) {
        (Some((state, last)), Some(new)) => (state, format!("{last}; {new}")),
        (Some(last), None) => last,
        (None, Some(new)) => (State::Ok, new),
        (None, None) if has_source => (State::Ok, String::new()),
        (None, None) => (State::Disabled, String::new()),
    }
}

/// Look for new versions if there is an update source, and install them if this is wanted.
pub(crate) async fn check_regularly(config: ResolvedConfig, updates: std::sync::Arc<Updates>) {
    let settings = config.effective.updates.clone();
    if settings.source.is_none() {
        return;
    }
    sleep(FIRST_CHECK).await;
    let mut known = None;
    loop {
        let own = settings.clone();
        let found = tokio::task::spawn_blocking(move || latest(&own)).await;
        let found = match found {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let delay = match found {
            Ok(version) if super::source::is_newer(&version) => {
                let version = version.to_string();
                if known.as_ref() != Some(&version) {
                    info!("kubelik {version} is available");
                }
                updates.set(Some(Ok(version.clone())));
                if settings.automatic {
                    install(&config, &version).await;
                }
                known = Some(version);
                CHECK
            }
            Ok(_) => {
                updates.set(None);
                CHECK
            }
            Err(problem) => {
                warn!("cannot look for new versions: {problem}");
                updates.set(Some(Err(problem)));
                CHECK_AFTER_ERROR
            }
        };
        sleep(delay).await;
    }
}

/// Start `kbk upgrade` outside of this service.
async fn install(config: &ResolvedConfig, version: &str) {
    let data_dir = &config.effective.data_dir;
    match Upgrade::read(data_dir) {
        // It would fail in the same way.
        Ok(Some(last)) if last.phase == Phase::Reverted && last.to.version == version => {
            return info!("not installing kubelik {version}, because it did not work before");
        }
        Ok(Some(last)) if last.phase == Phase::Trial => return,
        _ => {}
    }
    if std::env::var_os("NOTIFY_SOCKET").is_none() {
        return warn!("automatic upgrades need a service of systemd");
    }
    match public_key(&config.effective.updates) {
        Ok(Some(_)) => {}
        Ok(None) => return warn!("automatic upgrades need updates.publicKey"),
        Err(error) => return warn!("{error}"),
    }
    let Ok(program) = std::env::current_exe() else {
        return warn!("the program of the server is gone");
    };
    info!("installing kubelik {version}; journalctl shows more for the unit {UNIT}");
    let is_user = config.effective.mode == crate::config::Mode::Rootless;
    let mut command = Command::new("systemd-run");
    command
        .args(is_user.then_some("--user"))
        .args(["--quiet", "--collect", "--unit", UNIT]);
    // The settings of this service can come from its environment.
    let is_setting = |name: &str| {
        ["SSL_CERT_FILE", "SSL_CERT_DIR"].contains(&name)
            || name.starts_with("KBK_")
            || name.starts_with("XDG_")
    };
    for (name, value) in std::env::vars() {
        if is_setting(&name) {
            command.arg(format!("--setenv={name}={value}"));
        }
    }
    let settings = &config.effective.updates;
    let options = [
        ("--update-source", &settings.source),
        ("--update-public-key", &settings.public_key),
    ];
    let options = options.into_iter().filter_map(|(name, value)| {
        let value = value.as_ref()?;
        Some(format!("{name}={value}"))
    });
    let output = command
        .arg("--")
        .arg(program)
        .arg("upgrade")
        .args(configuration(config))
        .args(options)
        .stdin(Stdio::null())
        .output()
        .await;
    match output {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let message = String::from_utf8_lossy(&output.stderr);
            warn!("cannot start the upgrade: {}", message.trim());
        }
        Err(error) => warn!("cannot run systemd-run: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::upgrade::{FORMAT, Release};

    fn state(phase: Phase, from: &str, to: &str) -> Upgrade {
        let release = |version: &str| Release {
            version: version.to_owned(),
            ..Release::own()
        };
        Upgrade {
            format_version: FORMAT,
            phase,
            from: release(from),
            to: release(to),
            program: "/missing/kbk".into(),
            snapshot: PathBuf::new(),
            required: vec!["node".to_owned(), "dns".to_owned(), "gone".to_owned()],
            health_timeout_seconds: 0,
            starts: 1,
            has_last_state: true,
            problem: None,
        }
    }

    #[test]
    fn the_start_completes_what_was_interrupted() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let directory = directory.path();
        let begin = |phase, from: &str, to: &str, is_next: bool| {
            let mut state = state(phase, from, to);
            state.program = directory.join("kbk");
            let next = next(&state.program);
            if is_next {
                std::fs::write(&next, "").expect("write");
            }
            state.write(directory).expect("write");
            let trial = Trial::begin(directory).is_some();
            assert!(!is_next || !next.exists());
            let phase = Upgrade::read(directory)
                .expect("read")
                .map(|state| state.phase);
            (trial, phase)
        };
        let old = "0.0.1";
        assert_eq!(
            begin(Phase::Trial, old, VERSION, false),
            (true, Some(Phase::Trial))
        );
        assert_eq!(begin(Phase::Trial, VERSION, "9.0.0", true), (false, None));
        assert_eq!(begin(Phase::Trial, VERSION, "9.0.0", false), (false, None));
        assert_eq!(
            begin(Phase::Reverting, VERSION, "9.0.0", false),
            (false, Some(Phase::Reverted))
        );
        assert_eq!(
            begin(Phase::Confirmed, old, VERSION, false),
            (false, Some(Phase::Confirmed))
        );
        assert_eq!(begin(Phase::Confirmed, old, "9.0.0", false), (false, None));
        // Without the previous program, there is no way back.
        assert_eq!(begin(Phase::Reverting, old, VERSION, false), (false, None));
        std::fs::write(directory.join("kbk.previous"), "").expect("write");
        assert_eq!(
            begin(Phase::Reverting, old, VERSION, false),
            (false, Some(Phase::Reverting))
        );
    }

    fn status(dns: &str) -> Value {
        json!({
            "components": [
                {"name": "node", "state": "ok"},
                {"name": "metrics", "state": "failed", "message": "not needed"},
            ],
            "addons": [{"name": "dns", "state": dns, "message": "no image"}],
        })
    }

    #[test]
    fn everything_has_to_work_that_worked_before() {
        let required = ["node", "dns", "gone"].map(str::to_owned);
        assert_eq!(
            problems(&status("starting"), &required),
            ["dns is starting (no image)"]
        );
        assert!(problems(&status("ok"), &required).is_empty());
    }

    #[test]
    fn a_trial_does_not_wait_for_its_own_end() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let status = |has_source| {
            let (state, message) = describe(directory.path(), &Updates::default(), has_source);
            let state = serde_json::to_value(state).expect("serialize");
            json!({"components": [
                {"name": "node", "state": "ok"},
                {"name": UPDATES, "state": state, "message": message},
            ]})
        };
        let before = status(true);
        assert_eq!(before["components"][1]["state"], "ok");
        assert_eq!(parts(&before, "ok"), ["node"]);
        let trial = state(Phase::Trial, "0.0.1", VERSION);
        trial.write(directory.path()).expect("write");
        let during = status(true);
        assert_eq!(during["components"][1]["state"], "starting");
        let required = ["node", UPDATES].map(str::to_owned);
        assert!(problems(&during, &required).is_empty());
    }

    #[tokio::test]
    async fn a_new_version_fails_if_it_takes_too_long() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let trial = Trial {
            data_dir: directory.path().to_path_buf(),
            state: state(Phase::Trial, "0.0.1", VERSION),
        };
        let problem = trial.watch(async || Some(status("failed"))).await;
        assert_eq!(problem, "after 0 seconds, dns is failed (no image)");
        let state = Upgrade::read(directory.path())
            .expect("read")
            .expect("state");
        assert_eq!((state.phase, state.problem), (Phase::Trial, Some(problem)));
    }

    #[test]
    fn the_status_explains_versions() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let updates = Updates::default();
        let describe = |updates: &Updates, source| describe(directory.path(), updates, source);
        assert_eq!(describe(&updates, false), (State::Disabled, String::new()));
        updates.set(Some(Ok("9.1.0".to_owned())));
        assert_eq!(describe(&updates, true).1, "9.1.0 is available");
        let mut last = state(Phase::Reverted, VERSION, "9.0.0");
        last.problem = Some("broken".to_owned());
        last.write(directory.path()).expect("write");
        let expected = "returned from 9.0.0: broken; 9.1.0 is available";
        assert_eq!(describe(&updates, true), (State::Ok, expected.to_owned()));
    }
}
