//! A minimal OpenAPI v3 description.
//!
//! kubectl looks up here whether the server validates fields itself, and otherwise refuses to
//! create objects. Only types that users define have schemas, so `kubectl explain` does not work for
//! others.
//!
//! For objects of the kind `List`, kubectl uses the older version 2 instead, and only in Protobuf.
//! That document says which types exist, but not which fields they have.

use std::fmt::Write;
use std::iter;

use aws_lc_rs::digest::{SHA256, digest};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::header::{ACCEPT, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use prost::Message;
use serde_json::{Map, Value, json};

use super::discovery::check_version;
use super::http::AppState;
use crate::VERSION;
use crate::api::{self, ApiError, Resource, Review};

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
pub(super) async fn v2(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let catalog = state.registry.types();
    let types = all_versions(&catalog).into_iter();
    let types = types.filter(|(group, version)| catalog.remote(group, version).is_none());
    let types = types.flat_map(|(group, version)| {
        let resources: Vec<_> = catalog.in_version(group, version).collect();
        resources.into_iter().map(move |resource| {
            let identity = json!([{"group": group, "version": version, "kind": resource.kind}]);
            (schema_name(resource), identity, resource)
        })
    });
    let accept = headers.get(ACCEPT).and_then(|value| value.to_str().ok());
    // kubectl still asks for the older name, `spec.v2@v1.0+protobuf`.
    if !accept.is_some_and(|accept| accept.contains("proto-openapi.spec.v2")) {
        let definitions = types.map(|(name, identity, resource)| {
            let source = catalog.schema_source(resource);
            let mut schema = match source {
                Some(source) => custom_schema(source, "#/definitions/", true),
                None => json!({"type": "object"}),
            };
            schema[TYPE_EXTENSION] = identity;
            (name, schema)
        });
        let metadata = (METADATA.to_owned(), metadata_schema());
        let definitions: Map<_, _> = definitions.chain([metadata]).collect();
        return Json(json!({
            "swagger": "2.0",
            "info": {"title": "kubelik", "version": VERSION},
            "paths": {},
            "definitions": definitions,
        }))
        .into_response();
    }
    let schemas = types.map(|(name, identity, _)| {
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
            title: "kubelik".to_owned(),
            version: VERSION.to_owned(),
        }),
        definitions: Some(Definitions {
            schemas: schemas.collect(),
        }),
    };
    ([(CONTENT_TYPE, V2_PROTOBUF)], document.encode_to_vec()).into_response()
}

/// All groups with their versions, beginning with the core group.
fn all_versions(types: &api::Types) -> Vec<(&'static str, &'static str)> {
    let groups = types.groups().into_iter();
    let groups = groups.flat_map(|group| {
        let versions = types.versions(group).into_iter();
        versions.map(move |version| (group, version))
    });
    iter::once(("", "v1")).chain(groups).collect()
}

/// The name of the schema for a type, which begins with the domain of its group in reverse.
fn schema_name(resource: &Resource) -> String {
    let (group, version, kind) = (resource.group, resource.version(), resource.kind);
    if resource.is_custom() {
        let domain: Vec<_> = group.rsplit('.').collect();
        return format!("{}.{version}.{kind}", domain.join("."));
    }
    let package = if group.is_empty() { "core" } else { group };
    format!("io.k8s.{package}.{version}.{kind}")
}

const METADATA: &str = "io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta";

fn metadata_schema() -> Value {
    let text = |description: &str| json!({"type": "string", "description": description});
    let time = |description: &str| json!({"type": "string", "format": "date-time", "description": description});
    let number = |description: &str| json!({"type": "integer", "format": "int64", "description": description});
    let map = |description: &str| {
        json!({
            "type": "object",
            "description": description,
            "additionalProperties": {"type": "string"},
        })
    };
    let list = |kind: &str, description: &str| json!({"type": "array", "description": description, "items": {"type": kind}});
    json!({
        "type": "object",
        "description": "ObjectMeta is metadata that all persisted resources must have, which \
                        includes all objects users must create.",
        "properties": {
            "annotations": map("Annotations are values that tools store with an object. They \
                                cannot be used to select objects."),
            "creationTimestamp": time("CreationTimestamp is a timestamp representing the server \
                                       time when this object was created. Read-only."),
            "deletionGracePeriodSeconds": number("Number of seconds that the object has to end \
                                                  before it is removed. Read-only."),
            "deletionTimestamp": time("DeletionTimestamp is the time after which this object will \
                                       be removed. Read-only."),
            "finalizers": list("string", "Names of the components that have to do something \
                                          before the object is removed."),
            "generateName": text("GenerateName is the beginning of the name that the server \
                                  chooses if the name is missing."),
            "generation": number("Number that increases whenever the wanted state changes. \
                                  Read-only."),
            "labels": map("Labels are values that can be used to select objects."),
            "managedFields": list("object", "ManagedFields tells which fields belong to which \
                                             manager."),
            "name": text("Name must be unique within a namespace. Cannot be updated."),
            "namespace": text("Namespace defines the space within which each name must be unique. \
                               Cannot be updated."),
            "ownerReferences": list("object", "Objects that this object depends on. It is deleted \
                                               after all of them."),
            "resourceVersion": text("Value that changes with every change of the object. \
                                     Read-only."),
            "selfLink": text("Not used any more."),
            "uid": text("UID is the unique value in time and space for this object. Read-only."),
        },
    })
}

/// Add what all objects have to the schema of a custom type.
fn custom_schema(source: &Value, references: &str, is_old: bool) -> Value {
    if is_old && source[PRESERVE] == true {
        // Clients would refuse all other fields.
        return json!({"type": "object"});
    }
    let mut schema = source.clone();
    complete(&mut schema, true, references, is_old);
    schema
}

const PRESERVE: &str = "x-kubernetes-preserve-unknown-fields";

/// Add the fields of objects, and remove what version 2 does not have.
fn complete(schema: &mut Value, is_object: bool, references: &str, is_old: bool) {
    let Some(fields) = schema.as_object_mut() else {
        return;
    };
    let preserves = fields.get(PRESERVE).is_some_and(|value| *value == true);
    if is_old {
        let is_nullable = fields.remove("nullable").is_some_and(|value| value == true);
        for key in ["allOf", "anyOf", "oneOf", "not"] {
            fields.remove(key);
        }
        if is_nullable || preserves {
            fields.remove("items");
            fields.remove("properties");
        }
        let is_list = fields.get("type").is_some_and(|kind| kind == "array");
        if is_nullable || preserves || is_list && !fields.contains_key("items") {
            fields.remove("type");
        }
    }
    let mut optional = Vec::new();
    if let Some(Value::Object(properties)) = fields.get_mut("properties") {
        for (name, property) in properties {
            if is_old && property["nullable"] == true {
                optional.push(name.clone());
            }
            complete(property, false, references, is_old);
        }
    }
    if let Some(Value::Array(required)) = fields.get_mut("required") {
        required.retain(|name| !optional.iter().any(|other| name == other));
        if required.is_empty() {
            fields.remove("required");
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(schema) = fields.get_mut(key) {
            complete(schema, false, references, is_old);
        }
    }
    let is_embedded = fields.get("x-kubernetes-embedded-resource");
    let is_embedded = is_embedded.is_some_and(|value| *value == true) && !(is_old && preserves);
    if !is_object && !is_embedded {
        return;
    }
    let documentation = "https://git.k8s.io/community/contributors/devel/sig-architecture/\
                         api-conventions.md";
    let properties = fields.entry("properties").or_insert_with(|| json!({}));
    properties["apiVersion"] = json!({
        "type": "string",
        "description": format!(
            "APIVersion defines the versioned schema of this representation of an object. Servers \
             should convert recognized schemas to the latest internal value, and may reject \
             unrecognized values. More info: {documentation}#resources"
        ),
    });
    properties["kind"] = json!({
        "type": "string",
        "description": format!(
            "Kind is a string value representing the REST resource this object represents. Servers \
             may infer this from the endpoint the client submits requests to. Cannot be updated. In \
             CamelCase. More info: {documentation}#types-kinds"
        ),
    });
    let description = format!("Standard object's metadata. More info: {documentation}#metadata");
    let reference = format!("{references}{METADATA}");
    properties["metadata"] = if is_old {
        json!({"$ref": reference, "description": description})
    } else {
        // Nothing can be next to a reference in version 3.
        json!({"allOf": [{"$ref": reference}], "description": description, "default": {}})
    };
    if is_embedded {
        let required = fields.entry("required").or_insert_with(|| json!([]));
        if let Some(required) = required.as_array_mut() {
            for name in ["kind", "apiVersion"] {
                if !required.iter().any(|other| other == name) {
                    required.push(name.into());
                }
            }
        }
    }
}

pub(super) async fn index(State(state): State<AppState>) -> Json<Value> {
    let types = state.registry.types();
    let mut paths = Map::new();
    for (group, version) in all_versions(&types) {
        let path = path_of(group, version);
        if let Some(remote) = types.remote(group, version) {
            // Not every server describes its types.
            if let Some(url) = state.aggregator.openapi(remote) {
                let path = path.trim_start_matches('/').to_owned();
                paths.insert(path, json!({"serverRelativeURL": url}));
            }
            continue;
        }
        let mut url = format!("/openapi/v3{path}");
        // Clients keep documents until the URL changes.
        if types.in_version(group, version).any(Resource::is_custom) {
            let _ = write!(url, "?hash={}", hash(&document(&types, group, version)));
        }
        let path = path.trim_start_matches('/').to_owned();
        paths.insert(path, json!({"serverRelativeURL": url}));
    }
    Json(json!({"paths": paths}))
}

fn hash(document: &Value) -> String {
    let digest = digest(&SHA256, document.to_string().as_bytes());
    let bytes = digest.as_ref().iter().take(16);
    bytes.map(|byte| format!("{byte:02X}")).collect()
}

fn path_of(group: &str, version: &str) -> String {
    if group.is_empty() {
        format!("/api/{version}")
    } else {
        format!("/apis/{group}/{version}")
    }
}

pub(super) async fn core(State(state): State<AppState>) -> Json<Value> {
    Json(document(&state.registry.types(), "", "v1"))
}

pub(super) async fn group(
    State(state): State<AppState>,
    Path((group, version)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let types = state.registry.types();
    check_version(&types, &group, &version)?;
    Ok(Json(document(&types, &group, &version)))
}

fn document(types: &api::Types, group: &str, version: &str) -> Value {
    let mut paths = Map::new();
    let mut schemas = Map::new();
    let root = path_of(group, version);
    let operation = |kind: &str, action: &str| operation([group, version, kind], action);
    for resource in types.in_version(group, version) {
        let prefix = if resource.namespaced {
            "/namespaces/{namespace}"
        } else {
            ""
        };
        let collection = format!("{root}{prefix}/{}", resource.plural);
        let object = format!("{collection}/{{name}}");
        let mut get = operation(resource.kind, "get");
        if let Some(source) = types.schema_source(resource) {
            let references = "#/components/schemas/";
            let name = schema_name(resource);
            let mut schema = custom_schema(source, references, false);
            schema[TYPE_EXTENSION] = json!([get[TYPE_EXTENSION]]);
            get["responses"]["200"]["content"] = json!({
                "application/json": {"schema": {"$ref": format!("{references}{name}")}},
            });
            schemas.insert(name, schema);
            schemas.insert(METADATA.to_owned(), metadata_schema());
        }
        paths.insert(
            collection,
            json!({
                "parameters": path_parameters(resource, false),
                "post": operation(resource.kind, "post"),
            }),
        );
        let mut entry = json!({
            "parameters": path_parameters(resource, true),
            "put": operation(resource.kind, "put"),
            "patch": operation(resource.kind, "patch"),
        });
        if resource.is_custom() {
            entry["get"] = get;
        }
        paths.insert(object, entry);
    }
    for review in Review::in_group(group) {
        let post = operation(review.kind, "post");
        let prefix = if review.namespaced {
            "/namespaces/{namespace}"
        } else {
            ""
        };
        let path = format!("{root}{prefix}/{}", review.plural);
        paths.insert(path, json!({"post": post}));
    }
    let mut document = json!({
        "openapi": "3.0.0",
        "info": {"title": "kubelik", "version": VERSION},
        "paths": paths,
    });
    if !schemas.is_empty() {
        document["components"] = json!({"schemas": schemas});
    }
    document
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
fn operation([group, version, kind]: [&str; 3], action: &str) -> Value {
    json!({
        "x-kubernetes-action": action,
        TYPE_EXTENSION: {
            "group": group,
            "version": version,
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
