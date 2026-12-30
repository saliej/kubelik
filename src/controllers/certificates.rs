//! Requests for certificates: the signers of Kubernetes issue certificates for approved requests,
//! and requests disappear after a while, as in upstream.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use time::Duration;

use super::{Pass, condition, name, scope_of};
use crate::api::certificates::{
    APPROVED, CLIENT_SIGNER, DENIED, FAILED, KUBELET_CLIENT_SIGNER, KUBELET_SERVING_SIGNER,
    MASTERS, Subject, has_condition, parse_request,
};
use crate::api::document::{at, format_time, is_deleting, items, parse_timestamp, text};
use crate::api::{ApiError, CERTIFICATE_SIGNING_REQUESTS, DeleteOptions, Part};
use crate::pki::{Grant, Signer};

/// The longest life of an issued certificate, as `--cluster-signing-duration` in upstream.
const MAX_LIFETIME: Duration = Duration::days(365);
/// How long decided requests stay.
const DECIDED: Duration = Duration::hours(1);
/// How long requests wait for a decision.
const PENDING: Duration = Duration::hours(24);
const NODE_PREFIX: &str = "system:node:";
const NODES: &str = "system:nodes";

pub(super) fn reconcile(pass: &mut Pass, signer: Option<&Signer>) -> Result<(), ApiError> {
    let requests = pass.list(&CERTIFICATE_SIGNING_REQUESTS)?;
    for request in requests.iter().filter(|request| !is_deleting(request)) {
        let result = match expiry(request) {
            Some(time) if time <= pass.now => remove(pass, request),
            expiry => {
                if let Some(time) = expiry {
                    pass.wake_at(time);
                }
                match signer {
                    Some(signer) if needs_certificate(request) => sign(pass, signer, request),
                    _ => Ok(()),
                }
            }
        };
        pass.check(request, result);
    }
    Ok(())
}

fn needs_certificate(request: &Value) -> bool {
    has_condition(request, APPROVED)
        && !has_condition(request, FAILED)
        && text(request, &["status", "certificate"]).is_empty()
        && [CLIENT_SIGNER, KUBELET_CLIENT_SIGNER, KUBELET_SERVING_SIGNER]
            .contains(&text(request, &["spec", "signerName"]))
}

/// When a request is removed: an hour after the decision, a day after it was made without one, or
/// when its certificate expires.
fn expiry(request: &Value) -> Option<time::OffsetDateTime> {
    let decided = [APPROVED, DENIED, FAILED]
        .into_iter()
        .filter_map(|kind| condition(request, kind))
        .filter_map(|condition| {
            let time = text(condition, &["lastUpdateTime"]);
            let time = if time.is_empty() {
                text(condition, &["lastTransitionTime"])
            } else {
                time
            };
            parse_timestamp(time)
        })
        .max();
    match decided {
        Some(time) => Some(time + DECIDED),
        None => {
            let created = text(request, &["metadata", "creationTimestamp"]);
            parse_timestamp(created).map(|time| time + PENDING)
        }
    }
}

fn remove(pass: &Pass, request: &Value) -> Result<(), ApiError> {
    let options = DeleteOptions {
        uid: Some(text(request, &["metadata", "uid"]).to_owned()),
        ..DeleteOptions::default()
    };
    let scope = scope_of(&CERTIFICATE_SIGNING_REQUESTS, request);
    pass.registry
        .delete(&scope, name(request), &options)
        .map(drop)
}

fn sign(pass: &Pass, signer: &Signer, request: &Value) -> Result<(), ApiError> {
    let spec = &request["spec"];
    let grant = match parse_request(&spec["request"]).and_then(|subject| check(spec, &subject)) {
        Ok(grant) => grant,
        Err(message) => return fail(pass, request, "SignerValidationFailure", &message),
    };
    let pem = STANDARD
        .decode(text(spec, &["request"]))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    match signer.sign(&pem, &grant, pass.now) {
        Ok(certificate) => {
            let patch = json!({
                "metadata": {"resourceVersion": request["metadata"]["resourceVersion"]},
                "status": {
                    "conditions": items(at(request, &["status", "conditions"])),
                    "certificate": STANDARD.encode(certificate),
                },
            });
            pass.patch(&CERTIFICATE_SIGNING_REQUESTS, request, Part::Status, patch)
                .map(drop)
        }
        Err(message) => fail(pass, request, "SigningError", &message),
    }
}

/// What the signer of the request allows, as the signers of upstream check it.
fn check(spec: &Value, subject: &Subject) -> Result<Grant, String> {
    let usages: Vec<&str> = items(&spec["usages"])
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let signer = text(spec, &["signerName"]);
    let (needed, allowed): (&str, &[&str]) = match signer {
        KUBELET_SERVING_SIGNER => (
            "server auth",
            &["digital signature", "key encipherment", "server auth"],
        ),
        _ => (
            "client auth",
            &["digital signature", "key encipherment", "client auth"],
        ),
    };
    if !usages.contains(&needed) {
        return Err(format!("usages must include {needed:?}"));
    }
    if let Some(usage) = usages.iter().find(|usage| !allowed.contains(usage)) {
        return Err(format!(
            "usage {usage:?} is not allowed for signer {signer}"
        ));
    }
    match signer {
        CLIENT_SIGNER if subject.organizations.iter().any(|group| group == MASTERS) => {
            return Err(format!("the group {MASTERS} is not allowed"));
        }
        KUBELET_CLIENT_SIGNER | KUBELET_SERVING_SIGNER => {
            if !subject.common_name.starts_with(NODE_PREFIX)
                || subject.common_name.len() == NODE_PREFIX.len()
            {
                return Err(format!("the common name must start with {NODE_PREFIX:?}"));
            }
            if subject.organizations != [NODES] {
                return Err(format!("the organization must be exactly {NODES:?}"));
            }
            if !subject.emails.is_empty() || !subject.uris.is_empty() {
                return Err("email addresses and URIs are not allowed".to_owned());
            }
            let has_hosts = !subject.dns_names.is_empty() || !subject.ip_addresses.is_empty();
            match signer {
                KUBELET_CLIENT_SIGNER if has_hosts => {
                    return Err("DNS names and IP addresses are not allowed".to_owned());
                }
                KUBELET_SERVING_SIGNER if !has_hosts => {
                    return Err("at least one DNS name or IP address is required".to_owned());
                }
                _ => {}
            }
        }
        _ => {}
    }
    let requested = spec["expirationSeconds"].as_i64().map(Duration::seconds);
    Ok(Grant {
        client: needed == "client auth",
        server: needed == "server auth",
        key_encipherment: usages.contains(&"key encipherment"),
        lifetime: requested.map_or(MAX_LIFETIME, |requested| requested.min(MAX_LIFETIME)),
    })
}

fn fail(pass: &Pass, request: &Value, reason: &str, message: &str) -> Result<(), ApiError> {
    let now = format_time(pass.now);
    let mut conditions = items(at(request, &["status", "conditions"])).to_vec();
    conditions.push(json!({
        "type": FAILED,
        "status": "True",
        "reason": reason,
        "message": message,
        "lastUpdateTime": now,
        "lastTransitionTime": now,
    }));
    let patch = json!({
        "metadata": {"resourceVersion": request["metadata"]["resourceVersion"]},
        "status": {"conditions": conditions},
    });
    pass.patch(&CERTIFICATE_SIGNING_REQUESTS, request, Part::Status, patch)
        .map(drop)
}
