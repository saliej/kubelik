//! Requests about identities, whose answers are not stored.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::http::{AppState, blocking};
use super::resources::parse;
use crate::api::document::{is_deleting, items, now_timestamp, text, timestamp};
use crate::api::pod::validate_lifetime;
use crate::api::{ApiError, Cause, NODES, PODS, Review, SECRETS, SERVICE_ACCOUNTS, Scope};
use crate::auth::Identity;
use crate::auth::tokens::{Grant, ISSUER};

/// Every authenticated client may ask who it is.
pub(super) const WHO_AM_I: &str = "/apis/authentication.k8s.io/v1/selfsubjectreviews";
const DEFAULT_LIFETIME: i64 = 3600;

pub(super) fn find(path: &str) -> Option<&'static Review> {
    let (group, plural) = path.strip_prefix("/apis/")?.split_once("/v1/")?;
    Review::in_group(group).find(|review| review.plural == plural)
}

pub(super) async fn respond(
    state: AppState,
    review: &'static Review,
    request: Request,
) -> Result<Response, ApiError> {
    if request.method() != Method::POST {
        return Err(ApiError::method_not_allowed());
    }
    let identity = request.extensions().get::<Arc<Identity>>().cloned();
    let headers = request.headers().clone();
    let body = Bytes::from_request(request, &state)
        .await
        .map_err(|error| ApiError::bad_request(error.body_text()))?;
    let document = parse(&headers, &body, review.kind)?;
    let (spec, status) = match review.kind {
        "TokenReview" => {
            let spec = document["spec"].clone();
            let status = blocking(move || check_token(&state, &document["spec"])).await?;
            (spec, status)
        }
        _ => {
            let user = identity.map(|identity| identity.to_json());
            (Value::Null, json!({"userInfo": user}))
        }
    };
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
            if resource.kind == "Pod" && account != name {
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
    let mut grant = Grant {
        account: &account,
        bound: bound.as_ref(),
        audiences: audiences(spec),
        lifetime: Some(Duration::seconds(lifetime)),
    };
    if grant.audiences.is_empty() {
        grant.audiences.push(ISSUER.to_owned());
    }
    let token = state
        .authority
        .tokens
        .issue(&grant, OffsetDateTime::now_utc())?;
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
