//! Protobuf bodies of the requests for which kubectl always uses this format.
//!
//! The messages only contain the fields that the server needs. Unknown ones are skipped.

use prost::Message;
use serde_json::{Value, json};

use crate::api::ApiError;

pub(super) const MEDIA_TYPE: &str = "application/vnd.kubernetes.protobuf";
/// Every body starts with these bytes.
const MAGIC: &[u8] = b"k8s\0";

#[derive(Clone, PartialEq, Message)]
struct Envelope {
    #[prost(message, optional, tag = "1")]
    type_meta: Option<TypeMeta>,
    #[prost(bytes = "vec", tag = "2")]
    raw: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct TypeMeta {
    #[prost(string, tag = "2")]
    kind: String,
}

#[derive(Clone, PartialEq, Message)]
struct TokenRequest {
    #[prost(message, optional, tag = "2")]
    spec: Option<TokenRequestSpec>,
}

#[derive(Clone, PartialEq, Message)]
struct TokenRequestSpec {
    #[prost(string, repeated, tag = "1")]
    audiences: Vec<String>,
    #[prost(message, optional, tag = "3")]
    bound: Option<BoundObject>,
    #[prost(int64, optional, tag = "4")]
    expiration_seconds: Option<i64>,
}

#[derive(Clone, PartialEq, Message)]
struct BoundObject {
    #[prost(string, tag = "1")]
    kind: String,
    #[prost(string, tag = "2")]
    api_version: String,
    #[prost(string, tag = "3")]
    name: String,
    #[prost(string, tag = "4")]
    uid: String,
}

#[derive(Clone, PartialEq, Message)]
struct TokenReview {
    #[prost(message, optional, tag = "2")]
    spec: Option<TokenReviewSpec>,
}

#[derive(Clone, PartialEq, Message)]
struct TokenReviewSpec {
    #[prost(string, tag = "1")]
    token: String,
    #[prost(string, repeated, tag = "2")]
    audiences: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
struct AccessReview {
    #[prost(message, optional, tag = "2")]
    spec: Option<AccessReviewSpec>,
}

#[derive(Clone, PartialEq, Message)]
struct AccessReviewSpec {
    #[prost(message, optional, tag = "1")]
    resource: Option<ResourceAttributes>,
    #[prost(message, optional, tag = "2")]
    path: Option<PathAttributes>,
    /// The other fields do not exist if users ask about themselves.
    #[prost(string, tag = "3")]
    user: String,
    #[prost(string, repeated, tag = "4")]
    groups: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
struct ResourceAttributes {
    #[prost(string, tag = "1")]
    namespace: String,
    #[prost(string, tag = "2")]
    verb: String,
    #[prost(string, tag = "3")]
    group: String,
    #[prost(string, tag = "4")]
    version: String,
    #[prost(string, tag = "5")]
    resource: String,
    #[prost(string, tag = "6")]
    subresource: String,
    #[prost(string, tag = "7")]
    name: String,
}

#[derive(Clone, PartialEq, Message)]
struct PathAttributes {
    #[prost(string, tag = "1")]
    path: String,
    #[prost(string, tag = "2")]
    verb: String,
}

#[derive(Clone, PartialEq, Message)]
struct RulesReview {
    #[prost(message, optional, tag = "2")]
    spec: Option<RulesReviewSpec>,
}

#[derive(Clone, PartialEq, Message)]
struct RulesReviewSpec {
    #[prost(string, tag = "1")]
    namespace: String,
}

#[derive(Clone, PartialEq, Message)]
struct Eviction {
    #[prost(message, optional, tag = "2")]
    options: Option<DeleteOptions>,
}

#[derive(Clone, PartialEq, Message)]
struct DeleteOptions {
    #[prost(int64, optional, tag = "1")]
    grace_period_seconds: Option<i64>,
    #[prost(message, optional, tag = "2")]
    preconditions: Option<Preconditions>,
    #[prost(string, optional, tag = "4")]
    propagation_policy: Option<String>,
    #[prost(string, repeated, tag = "5")]
    dry_run: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
struct Preconditions {
    #[prost(string, optional, tag = "1")]
    uid: Option<String>,
    #[prost(string, optional, tag = "2")]
    resource_version: Option<String>,
}

/// Convert a body to the JSON form of the object.
pub(super) fn decode(body: &[u8], kind: &str) -> Result<Value, ApiError> {
    let invalid = |error: &dyn std::fmt::Display| {
        ApiError::bad_request(format!("the body is not a valid {kind}: {error}"))
    };
    let body = body
        .strip_prefix(MAGIC)
        .ok_or_else(|| invalid(&"the prefix is missing"))?;
    let envelope = Envelope::decode(body).map_err(|error| invalid(&error))?;
    let actual = envelope.type_meta.unwrap_or_default().kind;
    if actual != kind {
        return Err(invalid(&format!("it has the kind {actual:?}")));
    }
    let raw = envelope.raw.as_slice();
    Ok(match kind {
        "TokenRequest" => {
            let request = TokenRequest::decode(raw).map_err(|error| invalid(&error))?;
            let spec = request.spec.unwrap_or_default();
            let bound = spec.bound.map(|bound| {
                json!({
                    "kind": bound.kind,
                    "apiVersion": bound.api_version,
                    "name": bound.name,
                    "uid": bound.uid,
                })
            });
            json!({"spec": {
                "audiences": spec.audiences,
                "expirationSeconds": spec.expiration_seconds,
                "boundObjectRef": bound,
            }})
        }
        "TokenReview" => {
            let review = TokenReview::decode(raw).map_err(|error| invalid(&error))?;
            let spec = review.spec.unwrap_or_default();
            json!({"spec": {"token": spec.token, "audiences": spec.audiences}})
        }
        "SelfSubjectRulesReview" => {
            let review = RulesReview::decode(raw).map_err(|error| invalid(&error))?;
            json!({"spec": {"namespace": review.spec.unwrap_or_default().namespace}})
        }
        "SelfSubjectAccessReview" | "SubjectAccessReview" | "LocalSubjectAccessReview" => {
            let review = AccessReview::decode(raw).map_err(|error| invalid(&error))?;
            let spec = review.spec.unwrap_or_default();
            let mut json = json!({});
            if let Some(resource) = spec.resource {
                json["resourceAttributes"] = json!({
                    "namespace": resource.namespace,
                    "verb": resource.verb,
                    "group": resource.group,
                    "version": resource.version,
                    "resource": resource.resource,
                    "subresource": resource.subresource,
                    "name": resource.name,
                });
            }
            if let Some(path) = spec.path {
                json["nonResourceAttributes"] = json!({"path": path.path, "verb": path.verb});
            }
            if kind != "SelfSubjectAccessReview" {
                json["user"] = spec.user.into();
                json["groups"] = spec.groups.into();
            }
            json!({"spec": json})
        }
        "Eviction" => {
            let eviction = Eviction::decode(raw).map_err(|error| invalid(&error))?;
            let options = eviction.options.unwrap_or_default();
            let conditions = options.preconditions.unwrap_or_default();
            json!({"deleteOptions": {
                "gracePeriodSeconds": options.grace_period_seconds,
                "preconditions": {
                    "uid": conditions.uid,
                    "resourceVersion": conditions.resource_version,
                },
                "propagationPolicy": options.propagation_policy,
                "dryRun": options.dry_run,
            }})
        }
        // There is nothing to ask besides the kind.
        _ => json!({}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(kind: &str, message: &impl Message) -> Vec<u8> {
        let kind = kind.to_owned();
        let envelope = Envelope {
            type_meta: Some(TypeMeta { kind }),
            raw: message.encode_to_vec(),
        };
        [MAGIC, &envelope.encode_to_vec()].concat()
    }

    #[test]
    fn bodies_become_json() {
        let spec = TokenRequestSpec {
            audiences: vec!["vault".to_owned()],
            bound: None,
            expiration_seconds: Some(600),
        };
        let body = encode("TokenRequest", &TokenRequest { spec: Some(spec) });
        let request = decode(&body, "TokenRequest").expect("request");
        assert_eq!(request["spec"]["audiences"], json!(["vault"]));
        assert_eq!(request["spec"]["expirationSeconds"], 600);
        assert!(decode(&body, "TokenReview").is_err());
        assert!(decode(&body[1..], "TokenRequest").is_err());
        assert!(decode(b"k8s\0\xff", "TokenRequest").is_err());
    }
}
