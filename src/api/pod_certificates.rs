//! Certificates for Pods (`PodCertificateRequest` in `certificates.k8s.io`): the kubelet asks a
//! signer for a certificate of a key that it made for a Pod, and the signer issues it in the status.

use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use x509_parser::certification_request::X509CertificationRequest;
use x509_parser::prelude::FromDer;
use x509_parser::x509::SubjectPublicKeyInfo;

use super::certificates::is_signer_name;
use super::document::{at, items, parse_timestamp, text};
use super::error::Cause;
use super::validation::{is_dns_subdomain, is_qualified_name};
use super::{ApiError, POD_CERTIFICATE_REQUESTS, Registry};
use crate::auth::access::{Action, Target};

pub(crate) const ISSUED: &str = "Issued";
pub(crate) const DENIED: &str = "Denied";
pub(crate) const FAILED: &str = "Failed";
pub(crate) const KEY_TYPES: [&str; 6] = [
    "RSA3072",
    "RSA4096",
    "ECDSAP256",
    "ECDSAP384",
    "ECDSAP521",
    "ED25519",
];
pub(crate) const MIN_EXPIRATION_SECONDS: i64 = 3600;
pub(crate) const MAX_EXPIRATION_SECONDS: i64 = 7_862_400;
pub(crate) const DEFAULT_EXPIRATION_SECONDS: i64 = 86_400;
/// Signers of the Kubernetes project issue certificates for at most a day.
const KUBERNETES_MAX_EXPIRATION_SECONDS: i64 = 86_400;
/// How far from the ends of the validity a refresh has to start.
const REFRESH_MARGIN: Duration = Duration::minutes(10);
const STATUSES: [&str; 3] = ["True", "False", "Unknown"];
/// The most that user annotations may hold together, as for annotations of objects.
const MAX_ANNOTATIONS: usize = 256 * 1024;

/// The signer writes the status, so new requests start without one, as in upstream.
pub(super) fn prepare(request: &mut Value) {
    if let Some(fields) = request.as_object_mut() {
        fields.insert("status".to_owned(), json!({}));
    }
}

pub(super) fn set_defaults(request: &mut Value) {
    if let Some(spec) = request.get_mut("spec")
        && spec.is_object()
        && spec["maxExpirationSeconds"].is_null()
    {
        spec["maxExpirationSeconds"] = json!(DEFAULT_EXPIRATION_SECONDS);
    }
}

/// Check the lifetime that a request or a projection asks for, with the messages of upstream.
pub(crate) fn validate_lifetime(
    seconds: &Value,
    signer: &str,
    field: &str,
    causes: &mut Vec<Cause>,
) {
    let Some(value) = seconds.as_i64() else {
        return;
    };
    let detail = if signer.starts_with("kubernetes.io/")
        && value > KUBERNETES_MAX_EXPIRATION_SECONDS
    {
        format!(
            "if provided, maxExpirationSeconds must be <= {KUBERNETES_MAX_EXPIRATION_SECONDS} for \
             kubernetes.io signers"
        )
    } else if value > MAX_EXPIRATION_SECONDS {
        format!("if provided, maxExpirationSeconds must be <= {MAX_EXPIRATION_SECONDS}")
    } else if value < MIN_EXPIRATION_SECONDS {
        format!("if provided, maxExpirationSeconds must be >= {MIN_EXPIRATION_SECONDS}")
    } else {
        return;
    };
    causes.push(Cause::invalid(field, seconds, &detail));
}

/// Annotations for the signer have keys with a domain.
pub(crate) fn validate_user_annotations(annotations: &Value, field: &str, causes: &mut Vec<Cause>) {
    let Some(annotations) = annotations.as_object() else {
        return;
    };
    let mut size = 0;
    for (key, value) in annotations {
        size += key.len() + value.as_str().map_or(0, str::len);
        if !key.contains('/') || !is_qualified_name(&key.to_ascii_lowercase()) {
            let detail = "must be a qualified name with a domain prefix, like example.com/key";
            causes.push(Cause::invalid(field, &key.as_str().into(), detail));
        }
    }
    if size > MAX_ANNOTATIONS {
        let detail = format!("must have at most {MAX_ANNOTATIONS} bytes");
        causes.push(Cause::invalid(field, &json!("<value omitted>"), &detail));
    }
}

pub(super) fn validate(request: &Value, causes: &mut Vec<Cause>) {
    let spec = &request["spec"];
    let signer = text(spec, &["signerName"]);
    if signer.is_empty() {
        causes.push(Cause::required("spec.signerName", "Required value"));
    } else if !is_signer_name(signer) {
        let detail =
            "must be a fully qualified domain and path of the form 'example.com/signer-name'";
        causes.push(Cause::invalid("spec.signerName", &signer.into(), detail));
    }
    for field in ["podName", "serviceAccountName", "nodeName"] {
        let name = text(spec, &[field]);
        let path = format!("spec.{field}");
        if name.is_empty() {
            causes.push(Cause::required(path, "Required value"));
        } else if !is_dns_subdomain(name) {
            causes.push(Cause::invalid(
                path,
                &spec[field],
                "must be a DNS subdomain",
            ));
        }
    }
    for field in ["podUID", "serviceAccountUID", "nodeUID"] {
        if text(spec, &[field]).is_empty() {
            causes.push(Cause::required(format!("spec.{field}"), "Required value"));
        }
    }
    validate_lifetime(
        &spec["maxExpirationSeconds"],
        signer,
        "spec.maxExpirationSeconds",
        causes,
    );
    validate_user_annotations(
        &spec["unverifiedUserAnnotations"],
        "spec.unverifiedUserAnnotations",
        causes,
    );
    let key = match stub_request(spec) {
        Ok(key) => Some(key),
        Err(detail) => {
            let value = json!("<value omitted>");
            causes.push(Cause::invalid("spec.stubPKCS10Request", &value, &detail));
            None
        }
    };
    validate_status(request, key.as_deref(), causes);
}

/// The public key of the stub request, which the kubelet signed with the key of the Pod.
fn stub_request(spec: &Value) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let encoded = text(spec, &["stubPKCS10Request"]);
    if encoded.is_empty() {
        return Err("Required value".to_owned());
    }
    let der = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "must be base64".to_owned())?;
    let (_, request) = X509CertificationRequest::from_der(&der)
        .map_err(|error| format!("cannot read the request: {error}"))?;
    let key = &request.certification_request_info.subject_pki;
    let kind = key_type(key)?;
    let is_valid = if kind == "ECDSAP521" {
        // x509-parser does not know this curve.
        let algorithm = request.signature_algorithm.algorithm.to_id_string();
        algorithm == "1.2.840.10045.4.3.4"
            && aws_lc_rs::signature::UnparsedPublicKey::new(
                &aws_lc_rs::signature::ECDSA_P521_SHA512_ASN1,
                &*key.subject_public_key.data,
            )
            .verify(
                request.certification_request_info.raw,
                &request.signature_value.data,
            )
            .is_ok()
    } else {
        request.verify_signature().is_ok()
    };
    if !is_valid {
        return Err("the signature of the request is not valid".to_owned());
    }
    Ok(key.raw.to_vec())
}

/// One of the types of keys that upstream allows.
fn key_type(key: &SubjectPublicKeyInfo) -> Result<&'static str, String> {
    use x509_parser::public_key::PublicKey;
    let algorithm = key.algorithm.algorithm.to_id_string();
    let curve = key
        .algorithm
        .parameters
        .as_ref()
        .and_then(|parameters| parameters.as_oid().ok())
        .map(|oid| oid.to_id_string());
    let kind = match (algorithm.as_str(), curve.as_deref()) {
        ("1.3.101.112", _) => "ED25519",
        ("1.2.840.10045.2.1", Some("1.2.840.10045.3.1.7")) => "ECDSAP256",
        ("1.2.840.10045.2.1", Some("1.3.132.0.34")) => "ECDSAP384",
        ("1.2.840.10045.2.1", Some("1.3.132.0.35")) => "ECDSAP521",
        ("1.2.840.113549.1.1.1", _) => match key.parsed() {
            Ok(PublicKey::RSA(rsa)) if rsa.key_size() == 3072 => "RSA3072",
            Ok(PublicKey::RSA(rsa)) if rsa.key_size() == 4096 => "RSA4096",
            _ => return Err("RSA keys must have 3072 or 4096 bits".to_owned()),
        },
        _ => {
            let detail = format!("the key must be one of {}", KEY_TYPES.join(", "));
            return Err(detail);
        }
    };
    Ok(kind)
}

/// What the signer says: at most one decision, and with an issued certificate its times.
fn validate_status(request: &Value, key: Option<&[u8]>, causes: &mut Vec<Cause>) {
    let status = &request["status"];
    let conditions = items(&status["conditions"]);
    let mut seen = std::collections::HashSet::new();
    let mut decisions = Vec::new();
    for (index, condition) in conditions.iter().enumerate() {
        let path = |field: &str| format!("status.conditions[{index}].{field}");
        let kind = text(condition, &["type"]);
        if kind.is_empty() {
            causes.push(Cause::required(path("type"), "Required value"));
        } else if !seen.insert(kind) {
            causes.push(Cause::duplicate(path("type"), kind));
        }
        let state = text(condition, &["status"]);
        if !STATUSES.contains(&state) {
            causes.push(Cause::unsupported(path("status"), state, &STATUSES));
        }
        if text(condition, &["reason"]).is_empty() {
            causes.push(Cause::required(path("reason"), "Required value"));
        }
        if text(condition, &["lastTransitionTime"]).is_empty() {
            causes.push(Cause::required(
                path("lastTransitionTime"),
                "Required value",
            ));
        }
        if [ISSUED, DENIED, FAILED].contains(&kind) {
            decisions.push(kind);
            if state != "True" {
                let detail = "Issued, Denied, and Failed conditions must have status True";
                causes.push(Cause::invalid(path("status"), &state.into(), detail));
            }
        }
    }
    if decisions.len() > 1 {
        let detail = "at most one of Issued, Denied, or Failed may be set";
        causes.push(Cause::invalid(
            "status.conditions",
            &json!(decisions),
            detail,
        ));
    }
    let chain = text(status, &["certificateChain"]);
    let times = ["notBefore", "beginRefreshAt", "notAfter"];
    if decisions.first() != Some(&ISSUED) {
        if !chain.is_empty() {
            let detail = "may only be set together with an Issued condition";
            causes.push(Cause::forbidden("status.certificateChain", detail));
        }
        for field in times {
            if !status[field].is_null() {
                let detail = "may only be set together with an Issued condition";
                causes.push(Cause::forbidden(format!("status.{field}"), detail));
            }
        }
        return;
    }
    if let Err(detail) = check_issued(request, key) {
        causes.push(Cause::invalid(
            "status.certificateChain",
            &json!("<value omitted>"),
            &detail,
        ));
    }
}

/// An issued certificate is for the key of the request, and its times are the ones in the status.
fn check_issued(request: &Value, key: Option<&[u8]>) -> Result<(), String> {
    let status = &request["status"];
    let chain = text(status, &["certificateChain"]);
    if chain.is_empty() {
        return Err("must be set with an Issued condition".to_owned());
    }
    let time = |field: &str| {
        parse_timestamp(text(status, &[field]))
            .ok_or_else(|| format!("status.{field} must be set with an Issued condition"))
    };
    let (not_before, refresh, not_after) = (
        time("notBefore")?,
        time("beginRefreshAt")?,
        time("notAfter")?,
    );
    let mut leaf = None;
    for (index, pem) in x509_parser::pem::Pem::iter_from_buffer(chain.as_bytes()).enumerate() {
        let pem = pem.map_err(|error| format!("entry {index}: cannot read PEM: {error}"))?;
        if pem.label != "CERTIFICATE" {
            return Err(format!("entry {index} has bad block type: {}", pem.label));
        }
        let certificate = pem
            .parse_x509()
            .map_err(|error| format!("entry {index} does not parse as X.509: {error}"))?;
        if leaf.is_none() {
            let validity = certificate.validity();
            leaf = Some((
                certificate.public_key().raw.to_vec(),
                validity.not_before.to_datetime(),
                validity.not_after.to_datetime(),
            ));
        }
    }
    let Some((leaf_key, leaf_before, leaf_after)) = leaf else {
        return Err("must contain at least one certificate".to_owned());
    };
    if key.is_some_and(|key| key != leaf_key) {
        return Err("the leaf certificate is not for the public key of the request".to_owned());
    }
    let same = |a: OffsetDateTime, b: OffsetDateTime| a.unix_timestamp() == b.unix_timestamp();
    if !same(leaf_before, not_before) || !same(leaf_after, not_after) {
        return Err("notBefore and notAfter must be those of the leaf certificate".to_owned());
    }
    let lifetime = not_after - not_before;
    let max = request["spec"]["maxExpirationSeconds"]
        .as_i64()
        .unwrap_or(DEFAULT_EXPIRATION_SECONDS);
    if lifetime < Duration::seconds(MIN_EXPIRATION_SECONDS) {
        return Err(format!(
            "the certificate must be valid for at least {MIN_EXPIRATION_SECONDS} seconds"
        ));
    }
    if lifetime > Duration::seconds(max) {
        return Err(format!(
            "the certificate must not be valid for longer than maxExpirationSeconds ({max})"
        ));
    }
    if refresh < not_before + REFRESH_MARGIN || refresh > not_after - REFRESH_MARGIN {
        return Err(
            "beginRefreshAt must be at least 10 minutes after notBefore and before notAfter"
                .to_owned(),
        );
    }
    Ok(())
}

/// The kubelet makes a request for one key, so the request never changes.
pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["spec"] != old["spec"] {
        causes.push(Cause::invalid("spec", &new["spec"], "field is immutable"));
    }
}

/// An issued certificate and a decision stay, and after a decision nothing in the status changes.
pub(super) fn validate_status_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let is_decided = items(at(old, &["status", "conditions"]))
        .iter()
        .any(|condition| [ISSUED, DENIED, FAILED].contains(&text(condition, &["type"])));
    if is_decided && new["status"] != old["status"] {
        let detail = "the status cannot change after the request was issued, denied, or failed";
        causes.push(Cause::forbidden("status", detail));
        return;
    }
    for field in [
        "certificateChain",
        "notBefore",
        "beginRefreshAt",
        "notAfter",
    ] {
        let previous = &old["status"][field];
        if !previous.is_null() && new["status"][field] != *previous {
            let detail = "updates may not modify an issued certificate";
            causes.push(Cause::forbidden(format!("status.{field}"), detail));
        }
    }
    let decision = |request: &Value| {
        items(at(request, &["status", "conditions"]))
            .iter()
            .map(|condition| text(condition, &["type"]).to_owned())
            .find(|kind| [ISSUED, DENIED, FAILED].contains(&kind.as_str()))
    };
    if let Some(previous) = decision(old)
        && decision(new).as_ref() != Some(&previous)
    {
        let detail = format!("updates may not remove or replace the {previous} condition");
        causes.push(Cause::forbidden("status.conditions", &detail));
    }
}

impl Registry {
    /// Issuing, denying, or failing a request needs the right to sign for its signer.
    pub(super) fn check_pod_certificate_access(
        &self,
        new: &Value,
        old: &Value,
    ) -> Result<(), ApiError> {
        if new["status"] == old["status"] {
            return Ok(());
        }
        let signer = text(new, &["spec", "signerName"]);
        let domain = signer.split_once('/').map_or(signer, |(domain, _)| domain);
        let wildcard = format!("{domain}/*");
        for name in [signer, wildcard.as_str()] {
            let action = Action {
                verb: "sign".to_owned(),
                target: Target::Resource {
                    group: super::certificates::GROUP.to_owned(),
                    resource: "signers".to_owned(),
                    namespace: String::new(),
                    name: name.to_owned(),
                },
            };
            let requester = &self.requester;
            if requester
                .authorizer
                .is_allowed(self, &requester.identity, &action)?
            {
                return Ok(());
            }
        }
        let detail = format!("user not permitted to sign requests with signerName {signer:?}");
        let name = super::document::name(new);
        Err(ApiError::forbidden(
            &POD_CERTIFICATE_REQUESTS,
            name,
            &detail,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::document::format_time;

    /// A request for a new key, and a certificate for that key, valid from now for an hour.
    fn issued() -> (Value, Value) {
        use base64::Engine;
        let key = rcgen::KeyPair::generate().expect("key");
        let mut params = rcgen::CertificateParams::default();
        params.distinguished_name = rcgen::DistinguishedName::new();
        let stub = params.serialize_request(&key).expect("request");
        let now = OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .expect("time");
        let mut leaf = rcgen::CertificateParams::new(vec!["a.example".to_owned()]).expect("params");
        leaf.not_before = now;
        leaf.not_after = now + Duration::hours(1);
        let chain = leaf.self_signed(&key).expect("certificate").pem();
        let request = json!({"spec": {
            "signerName": "example.com/x", "podName": "web", "podUID": "1",
            "serviceAccountName": "default", "serviceAccountUID": "2",
            "nodeName": "node", "nodeUID": "3", "maxExpirationSeconds": 86400,
            "stubPKCS10Request": base64::engine::general_purpose::STANDARD.encode(stub.der()),
        }});
        let status = json!({
            "certificateChain": chain,
            "notBefore": format_time(now),
            "beginRefreshAt": format_time(now + Duration::minutes(30)),
            "notAfter": format_time(now + Duration::hours(1)),
            "conditions": [{"type": ISSUED, "status": "True", "reason": "Test",
                "lastTransitionTime": format_time(now)}],
        });
        (request, status)
    }

    fn fields(request: &Value) -> Vec<String> {
        let mut causes = Vec::new();
        validate(request, &mut causes);
        causes.into_iter().map(|cause| cause.field).collect()
    }

    #[test]
    fn issued_certificates_are_for_the_key_and_the_times() {
        let (mut request, status) = issued();
        assert!(fields(&request).is_empty());
        request["status"] = status.clone();
        assert!(fields(&request).is_empty(), "{:?}", fields(&request));
        // Another key.
        let (other, _) = issued();
        let mut wrong = other.clone();
        wrong["status"] = status.clone();
        assert_eq!(fields(&wrong), ["status.certificateChain"]);
        // Times that are not those of the certificate.
        let mut late = request.clone();
        late["status"]["notAfter"] = "2099-01-01T00:00:00Z".into();
        assert_eq!(fields(&late), ["status.certificateChain"]);
        // A certificate without a decision.
        let mut undecided = request.clone();
        undecided["status"]["conditions"] = json!([]);
        assert_eq!(fields(&undecided).len(), 4);
        // Once issued, it stays.
        let mut causes = Vec::new();
        validate_status_update(&undecided, &request, &mut causes);
        assert_eq!(causes.len(), 1);
    }

    #[test]
    fn lifetimes_have_bounds() {
        let (mut request, _) = issued();
        for (seconds, valid) in [
            (3599, false),
            (3600, true),
            (7_862_400, true),
            (7_862_401, false),
        ] {
            request["spec"]["maxExpirationSeconds"] = seconds.into();
            assert_eq!(fields(&request).is_empty(), valid, "{seconds}");
        }
        request["spec"]["signerName"] = "kubernetes.io/x".into();
        request["spec"]["maxExpirationSeconds"] = 86_401.into();
        assert_eq!(fields(&request), ["spec.maxExpirationSeconds"]);
        let mut causes = Vec::new();
        validate_lifetime(&json!(3599), "example.com/x", "f", &mut causes);
        assert!(
            causes[0].message.contains("must be >= 3600"),
            "{}",
            causes[0].message
        );
    }

    #[test]
    fn new_requests_have_no_status() {
        let (mut request, status) = issued();
        request["status"] = status;
        prepare(&mut request);
        assert_eq!(request["status"], json!({}));
    }
}
