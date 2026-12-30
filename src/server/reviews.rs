//! Requests about identities, whose answers are not stored.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::http::{AppState, blocking};
use super::resources::{Format, format, parse};
use crate::api::document::{is_deleting, items, now_timestamp, text, timestamp};
use crate::api::pod::validate_lifetime;
use crate::api::{ApiError, Cause, NODES, PODS, Review, SECRETS, SERVICE_ACCOUNTS, Scope};
use crate::auth::Identity;
use crate::auth::access::{Action, Target};
use crate::auth::tokens::{Grant, ISSUER};

const DEFAULT_LIFETIME: i64 = 3600;

/// The type of review at a path, and the namespace if it has one.
pub(super) fn find(path: &str) -> Option<(&'static Review, String)> {
    let (group, rest) = path.strip_prefix("/apis/")?.split_once("/v1/")?;
    let (namespace, plural) = match rest.strip_prefix("namespaces/") {
        Some(rest) => rest.split_once('/').filter(|(name, _)| !name.is_empty())?,
        None => ("", rest),
    };
    Review::in_group(group)
        .find(|review| review.plural == plural && review.namespaced != namespace.is_empty())
        .map(|review| (review, namespace.to_owned()))
}

pub(super) async fn respond(
    state: AppState,
    review: &'static Review,
    namespace: String,
    request: Request,
) -> Result<Response, ApiError> {
    if request.method() != Method::POST {
        return Err(ApiError::method_not_allowed());
    }
    let identity = request.extensions().get::<Arc<Identity>>().cloned();
    // The middleware always sets it. Without it, nobody has any permissions.
    let identity = identity.unwrap_or_else(|| Arc::new(Identity::anonymous()));
    let headers = request.headers().clone();
    if format(&headers, &HashMap::new())? != Format::Object {
        let message = "only the following media types are accepted: application/json";
        return Err(ApiError::new(406, "NotAcceptable", message));
    }
    let body = Bytes::from_request(request, &state)
        .await
        .map_err(|error| ApiError::bad_request(error.body_text()))?;
    let document = parse(&headers, &body, review.kind)?;
    let spec = document["spec"].clone();
    let status = blocking(move || {
        let spec = &document["spec"];
        match review.kind {
            "TokenReview" => check_token(&state, spec),
            "SelfSubjectReview" => Ok(json!({"userInfo": identity.to_json()})),
            "SelfSubjectRulesReview" => list_rules(&state, &identity, spec),
            "SelfSubjectAccessReview" => check_access(&state, &identity, spec),
            kind => {
                let requested = text(spec, &["resourceAttributes", "namespace"]);
                if kind == "LocalSubjectAccessReview" && requested != namespace {
                    return Err(ApiError::bad_request(
                        "spec.resourceAttributes.namespace must match the namespace of the request",
                    ));
                }
                check_access(&state, &subject(spec)?, spec)
            }
        }
    })
    .await?;
    let mut answer = json!({
        "kind": review.kind,
        "apiVersion": format!("{}/v1", review.group),
        "metadata": {"creationTimestamp": now_timestamp()},
        "status": status,
    });
    if !spec.is_null() {
        answer["spec"] = spec;
    }
    Ok((StatusCode::CREATED, Json(answer)).into_response())
}

/// The user that somebody asks about.
fn subject(spec: &Value) -> Result<Identity, ApiError> {
    let user = text(spec, &["user"]);
    let groups = items(&spec["groups"]).iter().filter_map(Value::as_str);
    let groups: Vec<_> = groups.map(str::to_owned).collect();
    if user.is_empty() && groups.is_empty() {
        let detail = "at least one of spec.user and spec.groups is required";
        return Err(ApiError::bad_request(detail));
    }
    Ok(Identity::new(user.to_owned(), groups))
}

/// Answer whether a user may do something.
fn check_access(state: &AppState, identity: &Identity, spec: &Value) -> Result<Value, ApiError> {
    let (resource, path) = (&spec["resourceAttributes"], &spec["nonResourceAttributes"]);
    let field = |attributes: &Value, key: &str| text(attributes, &[key]).to_owned();
    let action = match (resource.is_object(), path.is_object()) {
        (true, false) => {
            let mut plural = field(resource, "resource");
            let subresource = text(resource, &["subresource"]);
            if !subresource.is_empty() {
                plural = format!("{plural}/{subresource}");
            }
            Action {
                verb: field(resource, "verb"),
                target: Target::Resource {
                    group: field(resource, "group"),
                    resource: plural,
                    namespace: field(resource, "namespace"),
                    name: field(resource, "name"),
                },
            }
        }
        (false, true) => Action {
            verb: field(path, "verb"),
            target: Target::Path(field(path, "path")),
        },
        _ => {
            return Err(ApiError::bad_request(
                "exactly one of resourceAttributes and nonResourceAttributes is required",
            ));
        }
    };
    let allowed = state
        .authorizer
        .is_allowed(&state.registry, identity, &action)?;
    Ok(json!({"allowed": allowed}))
}

/// List what a user may do in a namespace.
fn list_rules(state: &AppState, identity: &Identity, spec: &Value) -> Result<Value, ApiError> {
    let namespace = text(spec, &["namespace"]);
    if namespace.is_empty() {
        return Err(ApiError::bad_request("no namespace on request"));
    }
    let (resources, paths) = state
        .authorizer
        .rules(&state.registry, identity, namespace)?;
    Ok(json!({"resourceRules": resources, "nonResourceRules": paths, "incomplete": false}))
}

fn audiences(spec: &Value) -> Vec<String> {
    let audiences = items(&spec["audiences"]).iter();
    audiences
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Answer whether a token is valid, and whose it is.
fn check_token(state: &AppState, spec: &Value) -> Result<Value, ApiError> {
    let token = text(spec, &["token"]);
    if token.is_empty() {
        return Err(ApiError::bad_request(
            "token is required for TokenReview in authentication",
        ));
    }
    let mut wanted = audiences(spec);
    if wanted.is_empty() {
        wanted.push(ISSUER.to_owned());
    }
    let now = OffsetDateTime::now_utc();
    let tokens = &state.authority.tokens;
    Ok(
        match tokens.identify(&state.registry, token, &wanted, now)? {
            Some((identity, audiences)) => json!({
                "authenticated": true,
                "user": identity.to_json(),
                "audiences": audiences,
            }),
            None => json!({"user": {}, "error": "invalid bearer token"}),
        },
    )
}

/// Issue a token for a ServiceAccount.
pub(super) fn issue(
    state: &AppState,
    scope: &Scope,
    name: &str,
    request: &Value,
) -> Result<Value, ApiError> {
    let account = state.registry.get(scope, name)?;
    let spec = &request["spec"];
    let mut causes = Vec::new();
    validate_lifetime(spec, "spec", &mut causes);
    let reference = &spec["boundObjectRef"];
    let bound = match text(reference, &["kind"]) {
        _ if reference.is_null() => None,
        "Pod" => Some(&PODS),
        "Secret" => Some(&SECRETS),
        "Node" => Some(&NODES),
        kind => {
            let detail = "must be one of Pod, Secret, Node";
            let field = "spec.boundObjectRef.kind";
            causes.push(Cause::invalid(field, &kind.into(), detail));
            None
        }
    };
    if !causes.is_empty() {
        return Err(ApiError::invalid(&SERVICE_ACCOUNTS, name, causes));
    }
    let bound = match bound {
        None => None,
        Some(resource) => {
            let scope = Scope {
                resource,
                namespace: scope.namespace.clone().filter(|_| resource.namespaced),
            };
            let bound_name = text(reference, &["name"]);
            let object = state.registry.get(&scope, bound_name)?;
            let uid = text(reference, &["uid"]);
            if !uid.is_empty() && uid != text(&object, &["metadata", "uid"]) {
                let detail = "the UID in the bound object reference does not match the object";
                return Err(ApiError::conflict(resource, bound_name, detail));
            }
            let account = text(&object, &["spec", "serviceAccountName"]);
            if resource.is(&PODS) && account != name {
                let detail = format!("the pod uses the service account {account:?}");
                return Err(ApiError::bad_request(detail));
            }
            if is_deleting(&object) {
                let detail = "the object is being deleted";
                return Err(ApiError::conflict(resource, bound_name, detail));
            }
            Some(object)
        }
    };
    let lifetime = spec["expirationSeconds"]
        .as_i64()
        .unwrap_or(DEFAULT_LIFETIME);
    let node = match bound
        .as_ref()
        .map(|bound| text(bound, &["spec", "nodeName"]))
    {
        None | Some("") => None,
        Some(node) => {
            let scope = Scope {
                resource: &NODES,
                namespace: None,
            };
            state.registry.get(&scope, node).ok()
        }
    };
    let mut grant = Grant {
        account: &account,
        bound: bound.as_ref(),
        node: node.as_ref(),
        audiences: audiences(spec),
        lifetime: Some(Duration::seconds(lifetime)),
    };
    if grant.audiences.is_empty() {
        grant.audiences.push(ISSUER.to_owned());
    }
    // A request that is only tried must not give access to anything.
    let token = if state.registry.store().is_dry_run() {
        String::new()
    } else {
        let tokens = &state.authority.tokens;
        tokens.issue(&grant, OffsetDateTime::now_utc())?
    };
    Ok(json!({
        "kind": "TokenRequest",
        "apiVersion": "authentication.k8s.io/v1",
        "metadata": {
            "name": name,
            "namespace": scope.namespace,
            "creationTimestamp": now_timestamp(),
        },
        "spec": {
            "audiences": grant.audiences,
            "expirationSeconds": lifetime,
            "boundObjectRef": reference,
        },
        "status": {
            "token": token,
            "expirationTimestamp": timestamp(Duration::seconds(lifetime)),
        },
    }))
}
