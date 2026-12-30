//! The state of the server and its add-ons, for `kbk status`.

use axum::Json;
use axum::extract::State as Shared;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::http::{AppState, blocking};
use crate::addons::{self, State};
use crate::agent::STARTING;
use crate::api::document::{at, format_time, items, text};
use crate::api::{ApiError, Filter, NODES, Scope, short_duration};
use crate::upgrade::{self, UPDATES};
use crate::{KUBERNETES_VERSION, VERSION};

pub(crate) const PATH: &str = "/kubelik/v1/status";
/// The name of the component that makes snapshots.
pub(super) const SNAPSHOTS: &str = "snapshots";
/// The name of the component that renews certificates.
pub(super) const CERTIFICATES: &str = "certificates";
/// The user should replace the certificate authority when less than this remains.
const AUTHORITY_WARNING: Duration = Duration::days(60);

/// A part of the server.
pub(super) struct Component {
    pub(super) name: &'static str,
    pub(super) state: State,
    message: String,
}

pub(super) async fn respond(Shared(state): Shared<AppState>) -> Result<Json<Value>, ApiError> {
    current(&state).await.map(Json)
}

/// The present state of all parts.
pub(super) async fn current(state: &AppState) -> Result<Value, ApiError> {
    let state = state.clone();
    blocking(move || {
        let components = components(&state)?;
        let mut addons = addons::status(&state.registry, state.addons.as_ref())?;
        // This one has no objects.
        addons.push(addons::AddonStatus {
            name: "loadBalancer",
            state: match &state.addons {
                Some(config) if config.load_balancer => State::Ok,
                _ => State::Disabled,
            },
            message: String::new(),
            drift: Vec::new(),
        });
        let states = components
            .iter()
            .map(|component| component.state)
            .chain(addons.iter().map(|addon| addon.state));
        let components: Vec<_> = components
            .iter()
            .map(|component| {
                json!({
                    "name": component.name,
                    "state": component.state,
                    "message": component.message,
                })
            })
            .collect();
        Ok(json!({
            "version": VERSION,
            "kubernetesVersion": KUBERNETES_VERSION,
            "startedAt": format_time(state.telemetry.started()),
            "state": worst(states),
            "components": components,
            "addons": addons,
        }))
    })
    .await
}

/// What the states of all parts mean for the whole.
fn worst(states: impl Iterator<Item = State>) -> State {
    states.fold(State::Ok, |worst, state| match (worst, state) {
        (State::Failed, _) | (_, State::Failed) => State::Failed,
        (State::Starting, _) | (_, State::Starting) => State::Starting,
        _ => State::Ok,
    })
}

pub(super) fn components(state: &AppState) -> Result<Vec<Component>, ApiError> {
    let reported = |name: &'static str| {
        let (state, message) = match state.telemetry.state(name) {
            Some(Ok(())) => (State::Ok, String::new()),
            Some(Err(message)) => (State::Failed, message),
            None => (State::Starting, String::new()),
        };
        Component {
            name,
            state,
            message,
        }
    };
    let size = state.registry.store().size()?;
    let datastore = match state.registry.store().write_error() {
        Some(message) => Component {
            name: "datastore",
            state: State::Failed,
            message: format!("the last change failed: {message}"),
        },
        None => Component {
            name: "datastore",
            state: State::Ok,
            message: match state.recovered {
                Some(time) => format!(
                    "{} KiB, was damaged and continued with the snapshot of {}",
                    size / 1024,
                    format_time(time)
                ),
                None => format!("{} KiB", size / 1024),
            },
        },
    };
    let mut components = vec![
        datastore,
        describe_snapshots(state)?,
        describe_certificates(state, OffsetDateTime::now_utc()),
        describe_updates(state),
        reported("controllers"),
    ];
    if state.access.is_none() {
        components.extend(["node", "network", "metrics"].map(|name| Component {
            name,
            state: State::Disabled,
            message: "this server cannot run Pods".to_owned(),
        }));
        return Ok(components);
    }
    let nodes = Scope {
        resource: &NODES,
        namespace: None,
    };
    let (nodes, _) = state.registry.list(&nodes, &Filter::default())?;
    components.push(describe_node(nodes.first()));
    components.push(reported("network"));
    let mut metrics = reported("metrics");
    let is_measured = state.meter.latest(OffsetDateTime::now_utc()).is_some();
    if metrics.state != State::Failed && !is_measured {
        metrics.state = State::Starting;
        "there are no measurements yet".clone_into(&mut metrics.message);
    }
    components.push(metrics);
    Ok(components)
}

fn describe_updates(state: &AppState) -> Component {
    let (part, message) =
        upgrade::describe(&state.data_dir, &state.updates, state.has_update_source);
    Component {
        name: UPDATES,
        state: part,
        message,
    }
}

fn describe_certificates(state: &AppState, now: OffsetDateTime) -> Component {
    let (expires, authority_expires) = {
        let certificates = state.certificates.borrow();
        (certificates.expires, certificates.authority_expires)
    };
    let failure = state.telemetry.state(CERTIFICATES).and_then(Result::err);
    let (state, message) = if let Some(failure) = failure {
        let message = format!("valid until {}; {failure}", expires.date());
        (State::Failed, message)
    } else if authority_expires - now < AUTHORITY_WARNING {
        let message = format!(
            "the certificate authority expires on {}; replace it with kbk cert rotate --all",
            authority_expires.date()
        );
        (State::Failed, message)
    } else {
        (State::Ok, format!("valid until {}", expires.date()))
    };
    Component {
        name: CERTIFICATES,
        state,
        message,
    }
}

/// There are none in the first minutes, which is fine.
fn describe_snapshots(state: &AppState) -> Result<Component, ApiError> {
    let list = state.snapshots.list()?;
    let mut message = match list.first() {
        Some(last) => {
            let age = OffsetDateTime::now_utc() - last.time;
            let age = short_duration(age.whole_seconds().max(0));
            format!("{}, the latest is {age} old", list.len())
        }
        None => "none yet".to_owned(),
    };
    let failure = state.telemetry.state(SNAPSHOTS).and_then(Result::err);
    let state = if let Some(failure) = failure {
        message = format!("{message}; {failure}");
        State::Failed
    } else {
        State::Ok
    };
    Ok(Component {
        name: SNAPSHOTS,
        state,
        message,
    })
}

fn describe_node(node: Option<&Value>) -> Component {
    let conditions = node.map_or(&Value::Null, |node| at(node, &["status", "conditions"]));
    let ready = items(conditions)
        .iter()
        .find(|condition| condition["type"] == "Ready");
    let pressure = items(conditions).iter().find(|condition| {
        ["DiskPressure", "MemoryPressure"].contains(&text(condition, &["type"]))
            && condition["status"] == "True"
    });
    let (state, message) = match (node, ready) {
        _ if let Some(pressure) = pressure => {
            (State::Failed, text(pressure, &["message"]).to_owned())
        }
        (Some(node), Some(ready)) if ready["status"] == "True" => (
            State::Ok,
            text(node, &["status", "nodeInfo", "containerRuntimeVersion"]).to_owned(),
        ),
        (_, Some(ready)) if ready["message"] == STARTING => (State::Starting, STARTING.to_owned()),
        (_, Some(ready)) => (State::Failed, text(ready, &["message"]).to_owned()),
        _ => (State::Starting, String::new()),
    };
    Component {
        name: "node",
        state,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_worst_state_counts() {
        use State::{Disabled, Failed, Ok, Starting};
        assert_eq!(worst([Ok, Disabled].into_iter()), Ok);
        assert_eq!(worst([Ok, Starting, Disabled].into_iter()), Starting);
        assert_eq!(worst([Failed, Starting, Ok].into_iter()), Failed);
    }

    #[test]
    fn nodes_explain_why_they_are_not_ready() {
        assert_eq!(describe_node(None).state, State::Starting);
        let node = |status: &str| {
            json!({"status": {
                "nodeInfo": {"containerRuntimeVersion": "containerd://2"},
                "conditions": [{"type": "Ready", "status": status, "message": "why"}],
            }})
        };
        let ready = describe_node(Some(&node("True")));
        assert_eq!(
            (ready.state, &*ready.message),
            (State::Ok, "containerd://2")
        );
        let other = describe_node(Some(&node("False")));
        assert_eq!((other.state, &*other.message), (State::Failed, "why"));
    }
}
