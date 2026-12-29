//! A minimal OpenAPI v3 description.
//!
//! kubectl looks up here whether the server validates fields itself, and otherwise refuses to
//! create objects. There are no schemas, so `kubectl explain` does not work.

use axum::Json;
use serde_json::{Map, Value, json};

use crate::VERSION;
use crate::api::{RESOURCES, Resource};

pub(super) async fn index() -> Json<Value> {
    Json(json!({"paths": {"api/v1": {"serverRelativeURL": "/openapi/v3/api/v1"}}}))
}

pub(super) async fn core() -> Json<Value> {
    let mut paths = Map::new();
    for resource in RESOURCES {
        let prefix = if resource.namespaced {
            "/api/v1/namespaces/{namespace}"
        } else {
            "/api/v1"
        };
        let collection = format!("{prefix}/{}", resource.plural);
        let object = format!("{collection}/{{name}}");
        paths.insert(
            collection,
            json!({
                "parameters": path_parameters(resource, false),
                "post": operation(resource, "post"),
            }),
        );
        paths.insert(
            object,
            json!({
                "parameters": path_parameters(resource, true),
                "put": operation(resource, "put"),
                "patch": operation(resource, "patch"),
            }),
        );
    }
    Json(json!({
        "openapi": "3.0.0",
        "info": {"title": "Konex", "version": VERSION},
        "paths": paths,
    }))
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
fn operation(resource: &Resource, action: &str) -> Value {
    json!({
        "x-kubernetes-action": action,
        "x-kubernetes-group-version-kind": {
            "group": "",
            "version": "v1",
            "kind": resource.kind,
        },
        "parameters": [{
            "name": "fieldValidation",
            "in": "query",
            "schema": {"type": "string", "enum": ["Ignore", "Warn", "Strict"]},
        }],
        "responses": {"200": {"description": "OK"}},
    })
}
