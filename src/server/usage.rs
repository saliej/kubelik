//! The group `metrics.k8s.io`, which `kubectl top` uses.
//!
//! Upstream needs a separate server for it. Here the agent has the numbers anyway.

use std::collections::{BTreeMap, HashMap};

use axum::Json;
use axum::extract::{Query, Request};
use axum::http::Method;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::http::{AppState, blocking};
use super::resources::{filter, is_true};
use crate::api::document::{format_time, now_timestamp, text};
use crate::api::{ApiError, NODES, PODS, Resource, Scope, USAGE_GROUP};
use crate::auth::access::{Action, Target};
use crate::usage::{Measurement, Usage};

/// A request for the usage of nodes or Pods.
pub(super) struct Question {
    resource: &'static Resource,
    namespace: Option<String>,
    name: Option<String>,
}

pub(super) fn find(path: &str) -> Option<Question> {
    let rest = path.strip_prefix("/apis/")?.strip_prefix(USAGE_GROUP)?;
    let version = Resource::version(USAGE_GROUP);
    let segments: Vec<_> = rest.strip_prefix('/')?.split('/').collect();
    let (first, segments) = segments.split_first()?;
    if *first != version || segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    let (resource, namespace, name) = match segments {
        ["nodes"] => (&NODES, None, None),
        ["nodes", name] => (&NODES, None, Some(*name)),
        ["pods"] => (&PODS, None, None),
        ["namespaces", namespace, "pods"] => (&PODS, Some(*namespace), None),
        ["namespaces", namespace, "pods", name] => (&PODS, Some(*namespace), Some(*name)),
        _ => return None,
    };
    Some(Question {
        resource,
        namespace: namespace.map(str::to_owned),
        name: name.map(str::to_owned),
    })
}

impl Question {
    /// What the client needs permission for.
    pub(super) fn action(self, method: &Method) -> Action {
        let verb = match method.as_str() {
            "GET" | "HEAD" if self.name.is_some() => "get".to_owned(),
            "GET" | "HEAD" => "list".to_owned(),
            other => other.to_ascii_lowercase(),
        };
        Action {
            verb,
            target: Target::Resource {
                group: USAGE_GROUP.to_owned(),
                resource: self.resource.plural.to_owned(),
                namespace: self.namespace.unwrap_or_default(),
                name: self.name.unwrap_or_default(),
            },
        }
    }
}

pub(super) async fn respond(
    state: AppState,
    question: Question,
    request: Request,
) -> Result<Response, ApiError> {
    if request.method() != Method::GET {
        return Err(ApiError::method_not_allowed());
    }
    let parameters = Query::<HashMap<String, String>>::try_from_uri(request.uri());
    let parameters = parameters
        .map(|Query(all)| all)
        .map_err(|error| ApiError::bad_request(error.body_text()))?;
    if is_true(&parameters, "watch") {
        return Err(ApiError::method_not_allowed());
    }
    let resource = question.resource;
    let filter = filter(resource, &parameters)?;
    let scope = Scope {
        resource,
        namespace: question.namespace,
    };
    let latest = state.meter.latest(OffsetDateTime::now_utc());
    let describe = move |object: &Value| describe(resource, object, latest.as_deref()?);
    let answer = match question.name {
        Some(name) => blocking(move || {
            let object = state.registry.get(&scope, &name)?;
            // Like upstream, there is no difference between an unknown object and unknown numbers.
            describe(&object).ok_or_else(|| ApiError::not_found(resource, &name))
        }),
        None => {
            return Ok(Json(
                blocking(move || {
                    let (objects, _) = state.registry.list(&scope, &filter)?;
                    Ok(json!({
                        "kind": format!("{}MetricsList", resource.kind),
                        "apiVersion": Resource::group_version(USAGE_GROUP),
                        "metadata": {},
                        "items": objects.iter().filter_map(describe).collect::<Vec<_>>(),
                    }))
                })
                .await?,
            )
            .into_response());
        }
    };
    Ok(Json(answer.await?).into_response())
}

/// The usage of a node or a Pod. `None` if it is not known.
fn describe(resource: &Resource, object: &Value, latest: &Measurement) -> Option<Value> {
    let mut answer = json!({
        "kind": format!("{}Metrics", resource.kind),
        "apiVersion": Resource::group_version(USAGE_GROUP),
        "metadata": {
            "name": object["metadata"]["name"],
            "creationTimestamp": now_timestamp(),
        },
        "timestamp": format_time(latest.time),
        "window": format!("{}s", latest.window.as_seconds_f32().round()),
    });
    for key in ["namespace", "labels"] {
        if let Some(value) = object["metadata"].get(key) {
            answer["metadata"][key] = value.clone();
        }
    }
    if resource.kind == "Node" {
        answer["usage"] = amounts(latest.node?);
        return Some(answer);
    }
    // The containers of other Pods are about to disappear.
    if text(object, &["status", "phase"]) != "Running" {
        return None;
    }
    let containers: &BTreeMap<_, _> = latest.pods.get(text(object, &["metadata", "uid"]))?;
    answer["containers"] = containers
        .iter()
        .map(|(name, usage)| json!({"name": name, "usage": amounts(*usage)}))
        .collect();
    Some(answer)
}

fn amounts(usage: Usage) -> Value {
    json!({
        "cpu": format!("{}n", usage.cpu),
        "memory": format!("{}Ki", usage.memory / 1024),
    })
}

#[cfg(test)]
mod tests {
    use time::Duration;

    use super::*;

    #[test]
    fn paths_and_permissions_match_the_metrics_server() {
        let action = |path: &str| find(path).map(|question| question.action(&Method::GET));
        let pod = action("/apis/metrics.k8s.io/v1beta1/namespaces/demo/pods/web").expect("pod");
        assert_eq!(pod.verb, "get");
        let Target::Resource {
            group,
            resource,
            namespace,
            name,
        } = pod.target
        else {
            panic!("not a resource");
        };
        assert_eq!(
            [&*group, &*resource, &*namespace, &*name],
            [USAGE_GROUP, "pods", "demo", "web"]
        );
        let nodes = action("/apis/metrics.k8s.io/v1beta1/nodes").expect("nodes");
        assert_eq!(nodes.verb, "list");
        for path in [
            "/apis/metrics.k8s.io/v1/nodes",
            "/apis/metrics.k8s.io/v1beta1",
            "/apis/metrics.k8s.io/v1beta1/pods/web",
            "/apis/metrics.k8s.io/v1beta1/namespaces//pods",
            "/apis/metrics.k8s.io/v1beta1/services",
        ] {
            assert!(find(path).is_none(), "{path}");
        }
    }

    #[test]
    fn pods_need_a_measurement() {
        let usage = Usage {
            cpu: 1_500_000,
            memory: 3 << 20,
        };
        let latest = Measurement {
            time: OffsetDateTime::UNIX_EPOCH,
            window: Duration::milliseconds(15_020),
            node: Some(usage),
            pods: [("1".to_owned(), [("main".to_owned(), usage)].into())].into(),
        };
        let pod = |uid: &str, phase: &str| {
            json!({
                "metadata": {"name": "web", "namespace": "demo", "uid": uid},
                "status": {"phase": phase},
            })
        };
        let found = describe(&PODS, &pod("1", "Running"), &latest).expect("pod");
        assert_eq!(found["apiVersion"], "metrics.k8s.io/v1beta1");
        assert_eq!(found["kind"], "PodMetrics");
        assert_eq!(found["window"], "15s");
        assert_eq!(
            found["containers"],
            json!([{"name": "main", "usage": {"cpu": "1500000n", "memory": "3072Ki"}}])
        );
        assert!(describe(&PODS, &pod("1", "Succeeded"), &latest).is_none());
        assert!(describe(&PODS, &pod("2", "Running"), &latest).is_none());
        let node = json!({"metadata": {"name": "pc"}});
        let found = describe(&NODES, &node, &latest).expect("node");
        assert_eq!(found["usage"]["cpu"], "1500000n");
    }
}
