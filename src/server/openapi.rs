//! A minimal OpenAPI v3 description.
//!
//! kubectl looks up here whether the server validates fields itself, and otherwise refuses to
//! create objects. There are no schemas, so `kubectl explain` does not work.

use std::iter;

use axum::Json;
use axum::extract::Path;
use serde_json::{Map, Value, json};

use super::http::check_group;
use crate::VERSION;
use crate::api::{API_VERSION, ApiError, Resource, Review};

pub(super) async fn index() -> Json<Value> {
    let mut paths = Map::new();
    let groups = Resource::groups();
    let groups = groups
        .iter()
        .map(|group| format!("apis/{group}/{API_VERSION}"));
    for path in iter::once(format!("api/{API_VERSION}")).chain(groups) {
        let url = json!({"serverRelativeURL": format!("/openapi/v3/{path}")});
        paths.insert(path, url);
    }
    Json(json!({"paths": paths}))
}

pub(super) async fn core() -> Json<Value> {
    Json(document(""))
}

pub(super) async fn group(Path(group): Path<String>) -> Result<Json<Value>, ApiError> {
    check_group(&group)?;
    Ok(Json(document(&group)))
}

fn document(group: &str) -> Value {
    let mut paths = Map::new();
    let root = if group.is_empty() {
        format!("/api/{API_VERSION}")
    } else {
        format!("/apis/{group}/{API_VERSION}")
    };
    for resource in Resource::in_group(group) {
        let prefix = if resource.namespaced {
            "/namespaces/{namespace}"
        } else {
            ""
        };
        let collection = format!("{root}{prefix}/{}", resource.plural);
        let object = format!("{collection}/{{name}}");
        paths.insert(
            collection,
            json!({
                "parameters": path_parameters(resource, false),
                "post": operation(group, resource.kind, "post"),
            }),
        );
        paths.insert(
            object,
            json!({
                "parameters": path_parameters(resource, true),
                "put": operation(group, resource.kind, "put"),
                "patch": operation(group, resource.kind, "patch"),
            }),
        );
    }
    for review in Review::in_group(group) {
        let post = operation(group, review.kind, "post");
        let prefix = if review.namespaced {
            "/namespaces/{namespace}"
        } else {
            ""
        };
        let path = format!("{root}{prefix}/{}", review.plural);
        paths.insert(path, json!({"post": post}));
    }
    json!({
        "openapi": "3.0.0",
        "info": {"title": "Konex", "version": VERSION},
        "paths": paths,
    })
}

fn path_parameters(resource: &Resource, has_name: bool) -> Vec<Value> {
    [("namespace", resource.namespaced), ("name", has_name)]
        .into_iter()
        .filter(|(_, is_used)| *is_used)
        .map(|(name, _)| {
            json!({
                "name": name,
                "in": "path",
                "required": true,
                "schema": {"type": "string"},
            })
        })
        .collect()
}

/// Request bodies are left out. If they listed strategic merge patches, kubectl would look for a
/// schema. Without them it uses what it knows about the built-in types.
fn operation(group: &str, kind: &str, action: &str) -> Value {
    json!({
        "x-kubernetes-action": action,
        "x-kubernetes-group-version-kind": {
            "group": group,
            "version": API_VERSION,
            "kind": kind,
        },
        "parameters": [{
            "name": "fieldValidation",
            "in": "query",
            "schema": {"type": "string", "enum": ["Ignore", "Warn", "Strict"]},
        }, {
            "name": "dryRun",
            "in": "query",
            "schema": {"type": "string", "enum": ["All"]},
        }],
        "responses": {"200": {"description": "OK"}},
    })
}
