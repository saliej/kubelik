//! A minimal OpenAPI v3 description.
//!
//! kubectl looks up here whether the server validates fields itself, and otherwise refuses to
//! create objects. There are no schemas, so `kubectl explain` does not work.
//!
//! For objects of the kind `List`, kubectl uses the older version 2 instead, and only in Protobuf.
//! That document says which types exist, but not which fields they have.

use std::iter;

use axum::Json;
use axum::extract::Path;
use axum::http::HeaderMap;
use axum::http::header::{ACCEPT, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use prost::Message;
use serde_json::{Map, Value, json};

use super::http::check_version;
use crate::VERSION;
use crate::api::{ApiError, Resource, Review};

const V2_PROTOBUF: &str = "application/com.github.proto-openapi.spec.v2.v1.0+protobuf";
const TYPE_EXTENSION: &str = "x-kubernetes-group-version-kind";

/// The parts of version 2 that are used. The messages are those of the project gnostic.
#[derive(Clone, PartialEq, Message)]
struct Document {
    #[prost(string, tag = "1")]
    swagger: String,
    #[prost(message, optional, tag = "2")]
    info: Option<Info>,
    #[prost(message, optional, tag = "9")]
    definitions: Option<Definitions>,
}

#[derive(Clone, PartialEq, Message)]
struct Info {
    #[prost(string, tag = "1")]
    title: String,
    #[prost(string, tag = "2")]
    version: String,
}

#[derive(Clone, PartialEq, Message)]
struct Definitions {
    #[prost(message, repeated, tag = "1")]
    schemas: Vec<NamedSchema>,
}

#[derive(Clone, PartialEq, Message)]
struct NamedSchema {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, optional, tag = "2")]
    value: Option<Schema>,
}

#[derive(Clone, PartialEq, Message)]
struct Schema {
    #[prost(message, optional, tag = "22")]
    kind: Option<Types>,
    #[prost(message, repeated, tag = "31")]
    extensions: Vec<Extension>,
}

#[derive(Clone, PartialEq, Message)]
struct Types {
    #[prost(string, repeated, tag = "1")]
    values: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
struct Extension {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, optional, tag = "2")]
    value: Option<Text>,
}

#[derive(Clone, PartialEq, Message)]
struct Text {
    #[prost(string, tag = "2")]
    yaml: String,
}

/// The document in version 2.
pub(super) async fn v2(headers: HeaderMap) -> Response {
    let groups = Resource::groups();
    let types = iter::once("").chain(groups).flat_map(|group| {
        Resource::in_group(group).map(move |resource| {
            let package = if group.is_empty() { "core" } else { group };
            let version = Resource::version(group);
            let name = format!("io.k8s.{package}.{version}.{}", resource.kind);
            let identity = json!([{"group": group, "version": version, "kind": resource.kind}]);
            (name, identity)
        })
    });
    let accept = headers.get(ACCEPT).and_then(|value| value.to_str().ok());
    // kubectl still asks for the older name, `spec.v2@v1.0+protobuf`.
    if !accept.is_some_and(|accept| accept.contains("proto-openapi.spec.v2")) {
        let definitions: Map<_, _> = types
            .map(|(name, identity)| (name, json!({"type": "object", TYPE_EXTENSION: identity})))
            .collect();
        return Json(json!({
            "swagger": "2.0",
            "info": {"title": "Konex", "version": VERSION},
            "paths": {},
            "definitions": definitions,
        }))
        .into_response();
    }
    let schemas = types.map(|(name, identity)| {
        let extension = Extension {
            name: TYPE_EXTENSION.to_owned(),
            // JSON is also YAML.
            value: Some(Text {
                yaml: identity.to_string(),
            }),
        };
        let value = Schema {
            kind: Some(Types {
                values: vec!["object".to_owned()],
            }),
            extensions: vec![extension],
        };
        NamedSchema {
            name,
            value: Some(value),
        }
    });
    let document = Document {
        swagger: "2.0".to_owned(),
        info: Some(Info {
            title: "Konex".to_owned(),
            version: VERSION.to_owned(),
        }),
        definitions: Some(Definitions {
            schemas: schemas.collect(),
        }),
    };
    ([(CONTENT_TYPE, V2_PROTOBUF)], document.encode_to_vec()).into_response()
}

pub(super) async fn index() -> Json<Value> {
    let mut paths = Map::new();
    let groups = Resource::groups();
    let groups = groups
        .iter()
        .map(|group| format!("apis/{}", Resource::group_version(group)));
    for path in iter::once("api/v1".to_owned()).chain(groups) {
        let url = json!({"serverRelativeURL": format!("/openapi/v3/{path}")});
        paths.insert(path, url);
    }
    Json(json!({"paths": paths}))
}

pub(super) async fn core() -> Json<Value> {
    Json(document(""))
}

pub(super) async fn group(Path(path): Path<(String, String)>) -> Result<Json<Value>, ApiError> {
    let (group, version) = path;
    check_version(&group, &version)?;
    Ok(Json(document(&group)))
}

fn document(group: &str) -> Value {
    let mut paths = Map::new();
    let root = if group.is_empty() {
        "/api/v1".to_owned()
    } else {
        format!("/apis/{}", Resource::group_version(group))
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
        TYPE_EXTENSION: {
            "group": group,
            "version": Resource::version(group),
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
