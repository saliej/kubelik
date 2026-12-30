//! The endpoints that tell clients which types exist.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::header::{ACCEPT, CONTENT_TYPE, VARY};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::http::AppState;
use crate::api::{ApiError, Resource, Review, Types, USAGE_GROUP};

const AGGREGATED_GROUP: &str = "apidiscovery.k8s.io";

pub(super) async fn core_versions(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(version) = aggregated(&headers) {
        return respond_with_all(&state, version, &[""]);
    }
    Json(json!({
        "kind": "APIVersions",
        "versions": ["v1"],
        "serverAddressByClientCIDRs": [],
    }))
    .into_response()
}

pub(super) async fn core_resources(State(state): State<AppState>) -> Json<Value> {
    Json(resource_list(&state.registry.types(), "", "v1"))
}

pub(super) async fn group_resources(
    State(state): State<AppState>,
    Path((group, version)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let types = state.registry.types();
    check_version(&types, &group, &version)?;
    Ok(Json(resource_list(&types, &group, &version)))
}

/// The entries of a version. Subresources follow their types.
fn entries(types: &Types, group: &str, version: &str) -> Vec<Value> {
    types
        .in_version(group, version)
        .flat_map(Resource::discovery)
        .chain(Review::in_group(group).map(Review::discovery))
        .chain(measured(group))
        .collect()
}

fn resource_list(types: &Types, group: &str, version: &str) -> Value {
    json!({
        "kind": "APIResourceList",
        "groupVersion": if group.is_empty() {
            version.to_owned()
        } else {
            format!("{group}/{version}")
        },
        "resources": entries(types, group, version),
    })
}

/// Entries for what is measured instead of stored.
fn measured(group: &str) -> impl Iterator<Item = Value> {
    let is_measured = group == USAGE_GROUP;
    let types = [
        ("nodes", "NodeMetrics", false),
        ("pods", "PodMetrics", true),
    ];
    let types = types.into_iter().filter(move |_| is_measured);
    types.map(|(name, kind, namespaced)| {
        json!({
            "name": name,
            "singularName": "",
            "namespaced": namespaced,
            "kind": kind,
            "verbs": ["get", "list"],
        })
    })
}

/// Fail if the group does not exist in this version.
pub(super) fn check_version(types: &Types, group: &str, version: &str) -> Result<(), ApiError> {
    if types.versions(group).contains(&version) {
        Ok(())
    } else {
        Err(ApiError::unknown_path())
    }
}

pub(super) async fn groups(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let types = state.registry.types();
    if let Some(version) = aggregated(&headers) {
        return respond_with_all(&state, version, &types.groups());
    }
    let groups = types.groups().into_iter();
    let groups: Vec<_> = groups.map(|group| describe_group(&types, group)).collect();
    Json(json!({
        "kind": "APIGroupList",
        "apiVersion": "v1",
        "groups": groups,
    }))
    .into_response()
}

pub(super) async fn one_group(
    State(state): State<AppState>,
    Path(group): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let types = state.registry.types();
    if types.versions(&group).is_empty() {
        return Err(ApiError::unknown_path());
    }
    let mut description = describe_group(&types, &group);
    description["kind"] = "APIGroup".into();
    description["apiVersion"] = "v1".into();
    Ok(Json(description))
}

fn describe_group(types: &Types, group: &str) -> Value {
    let versions = types.versions(group).into_iter().map(|version| {
        json!({
            "groupVersion": format!("{group}/{version}"),
            "version": version,
        })
    });
    let versions: Vec<_> = versions.collect();
    json!({
        "name": group,
        "versions": versions,
        "preferredVersion": versions.first(),
    })
}

/// The version of the format with all types in one answer, if the client prefers it.
fn aggregated(headers: &HeaderMap) -> Option<&'static str> {
    let accept = headers.get(ACCEPT)?.to_str().ok()?;
    accept.split(',').find_map(|format| {
        let mut parts = format.split(';').map(str::trim);
        let is_json = matches!(parts.next(), Some("application/json" | "*/*"));
        let parameters: Vec<_> = parts.filter(|part| !part.starts_with("q=")).collect();
        if parameters.is_empty() {
            // Formats that come later are only alternatives.
            return is_json.then_some(None);
        }
        let has = |parameter: &str| parameters.contains(&parameter);
        let is_wanted =
            is_json && has(&format!("g={AGGREGATED_GROUP}")) && has("as=APIGroupDiscoveryList");
        let version = ["v2", "v2beta1"]
            .into_iter()
            .find(|version| has(&format!("v={version}")));
        (is_wanted && version.is_some()).then_some(version)
    })?
}

/// All types of the groups.
fn respond_with_all(state: &AppState, format: &str, groups: &[&str]) -> Response {
    let types = &state.registry.types();
    let items = groups.iter().map(|group| {
        let versions = match *group {
            "" => vec!["v1"],
            group => types.versions(group),
        };
        let versions = versions.into_iter().map(|version| {
            let (entries, is_fresh) = match types.remote(group, version) {
                Some(remote) => state.aggregator.resources(remote),
                None => (entries(types, group, version), true),
            };
            json!({
                "version": version,
                "resources": nested(group, version, entries),
                "freshness": if is_fresh { "Current" } else { "Stale" },
            })
        });
        json!({
            "metadata": {"name": group, "creationTimestamp": null},
            "versions": versions.collect::<Vec<_>>(),
        })
    });
    let document = json!({
        "kind": "APIGroupDiscoveryList",
        "apiVersion": format!("{AGGREGATED_GROUP}/{format}"),
        "metadata": {},
        "items": items.collect::<Vec<_>>(),
    });
    let content =
        format!("application/json;g={AGGREGATED_GROUP};v={format};as=APIGroupDiscoveryList");
    let headers = [(CONTENT_TYPE, content), (VARY, "Accept".to_owned())];
    (headers, document.to_string()).into_response()
}

/// Put the entries of subresources, such as `pods/log`, below those of their types.
fn nested(group: &str, version: &str, entries: Vec<Value>) -> Vec<Value> {
    let mut resources: Vec<Value> = Vec::new();
    for entry in entries {
        let kind = json!({
            "group": entry.get("group").unwrap_or(&group.into()),
            "version": entry.get("version").unwrap_or(&version.into()),
            "kind": entry["kind"],
        });
        let name = entry["name"].as_str().unwrap_or_default();
        let scope = match entry["namespaced"] == true {
            true => "Namespaced",
            false => "Cluster",
        };
        let Some((parent, name)) = name.split_once('/') else {
            let mut resource = json!({
                "resource": name,
                "responseKind": kind,
                "scope": scope,
                "singularResource": entry["singularName"],
                "verbs": entry["verbs"],
            });
            for key in ["shortNames", "categories"] {
                if let Some(values) = entry.get(key) {
                    resource[key] = values.clone();
                }
            }
            resources.push(resource);
            continue;
        };
        let subresource = json!({
            "subresource": name,
            "responseKind": kind,
            "verbs": entry["verbs"],
        });
        let position = resources
            .iter()
            .position(|other| other["resource"] == parent);
        // Clients accept types that only have subresources.
        let position = position.unwrap_or_else(|| {
            resources.push(json!({"resource": parent, "scope": scope, "verbs": []}));
            resources.len() - 1
        });
        match resources[position].get_mut("subresources") {
            Some(Value::Array(others)) => others.push(subresource),
            _ => resources[position]["subresources"] = json!([subresource]),
        }
    }
    resources
}
