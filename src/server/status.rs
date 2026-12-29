//! The state of the server and its add-ons, for `knx status`.

use axum::Json;
use axum::extract::State as Shared;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::http::{AppState, blocking};
use crate::addons::{self, State};
use crate::agent::STARTING;
use crate::api::document::{at, format_time, items, text};
use crate::api::{ApiError, Filter, NODES, Scope};
use crate::{KUBERNETES_VERSION, VERSION};

pub(crate) const PATH: &str = "/konex/v1/status";

/// A part of the server.
pub(super) struct Component {
    pub(super) name: &'static str,
    pub(super) state: State,
    message: String,
}

pub(super) async fn respond(Shared(state): Shared<AppState>) -> Result<Json<Value>, ApiError> {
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
        Ok(Json(json!({
            "version": VERSION,
            "kubernetesVersion": KUBERNETES_VERSION,
            "startedAt": format_time(state.telemetry.started()),
            "state": worst(states),
            "components": components,
            "addons": addons,
        })))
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
            message: format!("{} KiB", size / 1024),
        },
    };
    let mut components = vec![datastore, reported("controllers")];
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

fn describe_node(node: Option<&Value>) -> Component {
    let conditions = node.map_or(&Value::Null, |node| at(node, &["status", "conditions"]));
    let ready = items(conditions)
        .iter()
        .find(|condition| condition["type"] == "Ready");
    let (state, message) = match (node, ready) {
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
