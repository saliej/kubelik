//! Requests for certificates (`certificates.k8s.io`): users ask for a certificate, somebody who may
//! approve for the signer approves, and the signer issues it.

use serde_json::{Value, json};
use x509_parser::certification_request::X509CertificationRequest;
use x509_parser::pem::parse_x509_pem;
use x509_parser::prelude::FromDer;

use super::document::{at, items, now_timestamp, text};
use super::error::Cause;
use super::validation::is_qualified_name;
use super::{ApiError, CERTIFICATE_SIGNING_REQUESTS, CLUSTER_TRUST_BUNDLES, Part, Registry};
use crate::auth::Identity;
use crate::auth::access::{Action, Target};

pub(crate) const GROUP: &str = "certificates.k8s.io";
pub(crate) const APPROVED: &str = "Approved";
pub(crate) const DENIED: &str = "Denied";
pub(crate) const FAILED: &str = "Failed";
/// Client certificates for the API server.
pub(crate) const CLIENT_SIGNER: &str = "kubernetes.io/kube-apiserver-client";
/// Client certificates for the kubelets of nodes.
pub(crate) const KUBELET_CLIENT_SIGNER: &str = "kubernetes.io/kube-apiserver-client-kubelet";
/// Serving certificates for the kubelets of nodes.
pub(crate) const KUBELET_SERVING_SIGNER: &str = "kubernetes.io/kubelet-serving";
/// Certificates that nobody issues, as in upstream.
pub(crate) const LEGACY_SIGNER: &str = "kubernetes.io/legacy-unknown";
/// The group that may do everything, which no requested certificate may name.
pub(crate) const MASTERS: &str = "system:masters";
const MIN_EXPIRATION_SECONDS: i64 = 600;
const USAGES: [&str; 22] = [
    "signing",
    "digital signature",
    "content commitment",
    "key encipherment",
    "key agreement",
    "data encipherment",
    "cert sign",
    "crl sign",
    "encipher only",
    "decipher only",
    "any",
    "server auth",
    "client auth",
    "code signing",
    "email protection",
    "s/mime",
    "ipsec end system",
    "ipsec tunnel",
    "ipsec user",
    "timestamping",
    "ocsp signing",
    "microsoft sgc",
];
const STATUSES: [&str; 3] = ["True", "False", "Unknown"];

/// The parts of a requested certificate that signers and admission check.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Subject {
    pub common_name: String,
    pub organizations: Vec<String>,
    pub dns_names: Vec<String>,
    pub ip_addresses: Vec<String>,
    pub emails: Vec<String>,
    pub uris: Vec<String>,
}

/// Names that every reader understands in the same way, so that what signers check is what the
/// certificate says: one attribute in each part, one common name, and text values.
fn check_names(subject: &x509_parser::x509::X509Name) -> Result<(), String> {
    // Go puts all values of a type into one part.
    if subject.iter().any(|part| {
        let mut kinds = part.iter().map(|attribute| attribute.attr_type());
        let first = kinds.next();
        first.is_none() || kinds.any(|kind| Some(kind) != first)
    }) {
        return Err("each part of the subject must have attributes of one type".to_owned());
    }
    if subject.iter_common_name().count() > 1 {
        return Err("the subject must have at most one common name".to_owned());
    }
    if subject.iter_attributes().any(|attribute| {
        attribute.as_str().is_err()
            || !matches!(
                attribute.attr_value().tag(),
                der_tag::PRINTABLE_STRING | der_tag::UTF8_STRING | der_tag::IA5_STRING
            )
    }) {
        return Err("the values of the subject must be printable or UTF-8 strings".to_owned());
    }
    Ok(())
}

mod der_tag {
    use x509_parser::der_parser::asn1_rs::Tag;
    pub(super) const PRINTABLE_STRING: Tag = Tag::PrintableString;
    pub(super) const UTF8_STRING: Tag = Tag::Utf8String;
    pub(super) const IA5_STRING: Tag = Tag::Ia5String;
}

/// Read the PEM request in `spec.request`, which JSON has in base64.
pub(crate) fn parse_request(request: &Value) -> Result<Subject, String> {
    use base64::Engine;
    let encoded = request.as_str().unwrap_or_default();
    let pem = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "must be base64".to_owned())?;
    let (_, pem) =
        parse_x509_pem(&pem).map_err(|_| "PEM block type must be CERTIFICATE REQUEST")?;
    if pem.label != "CERTIFICATE REQUEST" {
        return Err("PEM block type must be CERTIFICATE REQUEST".to_owned());
    }
    let (_, csr) = X509CertificationRequest::from_der(&pem.contents)
        .map_err(|error| format!("cannot read the request: {error}"))?;
    csr.verify_signature()
        .map_err(|_| "the signature of the request is not valid".to_owned())?;
    let info = &csr.certification_request_info;
    check_names(&info.subject)?;
    let names = |values: Vec<String>| values;
    let mut subject = Subject {
        common_name: info
            .subject
            .iter_common_name()
            .filter_map(|name| name.as_str().ok())
            .next()
            .unwrap_or_default()
            .to_owned(),
        organizations: names(
            info.subject
                .iter_organization()
                .filter_map(|name| name.as_str().ok().map(str::to_owned))
                .collect(),
        ),
        ..Subject::default()
    };
    for extension in csr.requested_extensions().into_iter().flatten() {
        use x509_parser::extensions::{GeneralName, ParsedExtension};
        if let ParsedExtension::SubjectAlternativeName(names) = extension {
            for name in &names.general_names {
                match name {
                    GeneralName::DNSName(name) => subject.dns_names.push((*name).to_owned()),
                    GeneralName::RFC822Name(name) => subject.emails.push((*name).to_owned()),
                    GeneralName::URI(name) => subject.uris.push((*name).to_owned()),
                    GeneralName::IPAddress(bytes) => subject.ip_addresses.push(ip_text(bytes)),
                    _ => {}
                }
            }
        }
    }
    Ok(subject)
}

fn ip_text(bytes: &[u8]) -> String {
    match bytes.len() {
        4 => std::net::Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string(),
        16 => {
            let mut octets = [0; 16];
            octets.copy_from_slice(bytes);
            std::net::Ipv6Addr::from(octets).to_string()
        }
        _ => String::new(),
    }
}

/// The user who asks for the certificate, as the server knows it. Clients cannot choose it.
pub(super) fn set_requester(request: &mut Value, identity: &Identity) {
    let spec = &mut request["spec"];
    spec["username"] = identity.user.as_str().into();
    spec["uid"] = identity.uid.as_str().into();
    spec["groups"] = json!(identity.groups);
    if identity
        .extra
        .as_object()
        .is_some_and(|extra| !extra.is_empty())
    {
        spec["extra"] = identity.extra.clone();
    } else if let Some(spec) = spec.as_object_mut() {
        spec.remove("extra");
    }
    for key in ["uid", "username"] {
        if spec[key] == ""
            && let Some(spec) = spec.as_object_mut()
        {
            spec.remove(key);
        }
    }
    if let Some(fields) = request.as_object_mut() {
        fields.remove("status");
    }
}

/// The request itself is checked once: it cannot change, and stored requests stay usable when the
/// checks become stricter.
pub(super) fn validate_new(request: &Value, causes: &mut Vec<Cause>) {
    let encoded = &request["spec"]["request"];
    if !text(request, &["spec", "request"]).is_empty()
        && let Err(detail) = parse_request(encoded)
    {
        causes.push(Cause::invalid("spec.request", &json!("<request>"), &detail));
    }
}

pub(super) fn validate(request: &Value, causes: &mut Vec<Cause>) {
    let spec = &request["spec"];
    if text(spec, &["request"]).is_empty() {
        causes.push(Cause::required("spec.request", "Required value"));
    }
    let signer = text(spec, &["signerName"]);
    if signer.is_empty() {
        causes.push(Cause::required("spec.signerName", "Required value"));
    } else if !is_signer_name(signer) {
        let detail =
            "must be a fully qualified domain and path of the form 'example.com/signer-name'";
        causes.push(Cause::invalid("spec.signerName", &signer.into(), detail));
    } else if signer == LEGACY_SIGNER {
        let detail = "the legacy signerName is not allowed via this API version";
        causes.push(Cause::invalid("spec.signerName", &signer.into(), detail));
    }
    let expiration = &spec["expirationSeconds"];
    if expiration
        .as_i64()
        .is_some_and(|seconds| seconds < MIN_EXPIRATION_SECONDS)
    {
        let detail =
            format!("may not specify a duration less than {MIN_EXPIRATION_SECONDS} seconds");
        causes.push(Cause::invalid(
            "spec.expirationSeconds",
            expiration,
            &detail,
        ));
    }
    let usages = items(&spec["usages"]);
    if usages.is_empty() {
        causes.push(Cause::required("spec.usages", "usages must be provided"));
    }
    let mut seen = std::collections::HashSet::new();
    for (index, usage) in usages.iter().enumerate() {
        let usage = usage.as_str().unwrap_or_default();
        let field = format!("spec.usages[{index}]");
        if !USAGES.contains(&usage) {
            causes.push(Cause::unsupported(field, usage, &USAGES));
        } else if !seen.insert(usage) {
            causes.push(Cause::duplicate(field, usage));
        }
    }
    conditions(request, causes);
}

/// The request itself never changes.
pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["spec"] != old["spec"] {
        causes.push(Cause::invalid("spec", &new["spec"], "field is immutable"));
    }
}

/// A certificate stays once it is issued, and so do an approval and a denial.
pub(super) fn validate_status_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let certificate = text(old, &["status", "certificate"]);
    let issued = text(new, &["status", "certificate"]);
    if !certificate.is_empty() && issued != certificate {
        let detail = "updates may not modify existing certificate content";
        causes.push(Cause::forbidden("status.certificate", detail));
    } else if issued != certificate
        && let Err(detail) = check_certificates(issued)
    {
        let value = json!("<certificate data>");
        causes.push(Cause::invalid("status.certificate", &value, &detail));
    }
    for kind in [APPROVED, DENIED] {
        if has_condition(old, kind) && !has_condition(new, kind) {
            let detail = format!("updates may not remove a condition of type {kind:?}");
            causes.push(Cause::forbidden("status.conditions", &detail));
        }
    }
}

fn conditions(request: &Value, causes: &mut Vec<Cause>) {
    let conditions = items(at(request, &["status", "conditions"]));
    let mut seen = std::collections::HashSet::new();
    for (index, condition) in conditions.iter().enumerate() {
        let path = |field: &str| format!("status.conditions[{index}].{field}");
        let kind = text(condition, &["type"]);
        if kind.is_empty() {
            causes.push(Cause::required(path("type"), "Required value"));
        }
        let status = text(condition, &["status"]);
        if !STATUSES.contains(&status) {
            causes.push(Cause::unsupported(path("status"), status, &STATUSES));
        }
        if [APPROVED, DENIED, FAILED].contains(&kind) {
            if !seen.insert(kind) {
                causes.push(Cause::duplicate(path("type"), kind));
            }
            if kind != FAILED && status != "True" {
                let detail = "Approved and Denied conditions must have status True";
                causes.push(Cause::invalid(path("status"), &status.into(), detail));
            }
        }
    }
    if has_condition(request, APPROVED) && has_condition(request, DENIED) {
        let detail = "Approved and Denied conditions are mutually exclusive";
        causes.push(Cause::invalid(
            "status.conditions",
            &json!(conditions),
            detail,
        ));
    }
    let certificate = text(request, &["status", "certificate"]);
    if !certificate.is_empty() {
        if has_condition(request, DENIED) {
            let detail = "a certificate cannot be issued for a denied request";
            causes.push(Cause::forbidden("status.certificate", detail));
        }
        if !has_condition(request, APPROVED) {
            let detail = "a certificate can only be issued for an approved request";
            causes.push(Cause::forbidden("status.certificate", detail));
        }
    }
}

/// One or more PEM certificates and nothing else, as upstream requires.
fn check_certificates(encoded: &str) -> Result<(), String> {
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "must be base64".to_owned())?;
    let mut count = 0;
    for pem in x509_parser::pem::Pem::iter_from_buffer(&data) {
        let pem = pem.map_err(|error| format!("cannot read PEM: {error}"))?;
        if pem.label != "CERTIFICATE" {
            return Err(format!(
                "only CERTIFICATE PEM blocks are allowed, found {:?}",
                pem.label
            ));
        }
        pem.parse_x509()
            .map_err(|error| format!("cannot read the certificate: {error}"))?;
        count += 1;
    }
    if count == 0 {
        return Err("must contain at least one CERTIFICATE PEM block".to_owned());
    }
    Ok(())
}

/// Conditions in an order that does not depend on how they were written.
fn sorted_conditions(request: &Value) -> Vec<&Value> {
    let mut conditions: Vec<_> = items(at(request, &["status", "conditions"]))
        .iter()
        .collect();
    conditions.sort_by_key(|condition| condition.to_string());
    conditions
}

/// Trust anchors of a signer have names that start with the name of the signer, and others have
/// no colon, as in upstream.
pub(super) fn validate_bundle(bundle: &Value, causes: &mut Vec<Cause>) {
    let name = text(bundle, &["metadata", "name"]);
    let signer = text(bundle, &["spec", "signerName"]);
    let subdomain = |rest: &str, causes: &mut Vec<Cause>| {
        if !super::validation::is_dns_subdomain(rest) {
            let detail = "a lowercase RFC 1123 subdomain must consist of lower case alphanumeric \
                          characters, '-' or '.', and must start and end with an alphanumeric \
                          character";
            causes.push(Cause::invalid("metadata.name", &name.into(), detail));
        }
    };
    if signer.is_empty() {
        if name.contains(':') {
            let detail = "ClusterTrustBundle without signer name must not have \":\" in its name";
            causes.push(Cause::invalid("metadata.name", &name.into(), detail));
        } else if !name.is_empty() {
            subdomain(name, causes);
        }
    } else if !is_signer_name(signer) {
        let detail =
            "must be a fully qualified domain and path of the form 'example.com/signer-name'";
        causes.push(Cause::invalid("spec.signerName", &signer.into(), detail));
    } else {
        let prefix = format!("{}:", signer.replace('/', ":"));
        match name.strip_prefix(&prefix) {
            Some(rest) => subdomain(rest, causes),
            None => {
                let detail = format!(
                    "ClusterTrustBundle for signerName {signer} must be named with prefix {prefix}"
                );
                causes.push(Cause::invalid("metadata.name", &name.into(), &detail));
            }
        }
    }
    let anchors = text(bundle, &["spec", "trustBundle"]);
    if anchors.is_empty() {
        causes.push(Cause::required("spec.trustBundle", "Required value"));
    } else if let Err(detail) = check_anchors(anchors) {
        causes.push(Cause::invalid(
            "spec.trustBundle",
            &json!("<value omitted>"),
            &detail,
        ));
    }
}

/// The object without what the garbage collector and the server change, which writers of trust
/// anchors may change without the right to attest. Labels need the right, unlike in upstream,
/// because they decide which bundles Pods get.
fn without_gc_fields(bundle: &Value) -> Value {
    let mut bundle = bundle.clone();
    if let Some(metadata) = bundle["metadata"].as_object_mut() {
        for key in [
            "ownerReferences",
            "finalizers",
            "resourceVersion",
            "managedFields",
            "generation",
        ] {
            metadata.remove(key);
        }
    }
    bundle
}

pub(super) fn validate_bundle_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let signer = &new["spec"]["signerName"];
    if signer.as_str().unwrap_or_default() != text(old, &["spec", "signerName"]) {
        causes.push(Cause::invalid(
            "spec.signerName",
            signer,
            "field is immutable",
        ));
    }
}

/// Certificates of authorities in PEM, each once and without headers.
fn check_anchors(anchors: &str) -> Result<(), String> {
    let mut in_block = false;
    for line in anchors.lines() {
        if line.starts_with("-----BEGIN ") {
            in_block = true;
        } else if line.starts_with("-----END ") {
            in_block = false;
        } else if in_block && line.contains(':') {
            return Err("PEM blocks must not have headers".to_owned());
        }
    }
    let mut seen = Vec::new();
    for (index, pem) in x509_parser::pem::Pem::iter_from_buffer(anchors.as_bytes()).enumerate() {
        let pem = pem.map_err(|error| format!("entry {index}: cannot read PEM: {error}"))?;
        if pem.label != "CERTIFICATE" {
            return Err(format!("entry {index} has bad block type: {}", pem.label));
        }
        let certificate = pem
            .parse_x509()
            .map_err(|error| format!("entry {index} does not parse as X.509: {error}"))?;
        if !certificate.is_ca() {
            return Err(format!("entry {index} does not have the CA bit set"));
        }
        if let Some(first) = seen.iter().position(|seen: &Vec<u8>| *seen == pem.contents) {
            return Err(format!(
                "duplicate trust anchor (indices [{first} {index}])"
            ));
        }
        seen.push(pem.contents.clone());
    }
    if seen.is_empty() {
        return Err("at least one trust anchor must be provided".to_owned());
    }
    Ok(())
}

pub(crate) fn has_condition(request: &Value, kind: &str) -> bool {
    items(at(request, &["status", "conditions"]))
        .iter()
        .any(|condition| condition["type"] == kind && condition["status"] == "True")
}

pub(super) fn is_signer_name(name: &str) -> bool {
    let Some((domain, path)) = name.split_once('/') else {
        return false;
    };
    domain.contains('.')
        && super::validation::is_dns_subdomain(domain)
        && !path.is_empty()
        && is_qualified_name(&format!("{domain}/{path}"))
}

/// The status of the new object for a write to `/status` or `/approval`. `/status` cannot
/// approve or deny, and `/approval` cannot issue a certificate.
pub(super) fn combine_status(old: &Value, changed: &Value, is_approval: bool) -> Value {
    let old_status = &old["status"];
    let mut status = if is_approval {
        let mut status = old_status.clone();
        if status.is_null() {
            status = json!({});
        }
        match &changed["status"]["conditions"] {
            Value::Null => {
                if let Some(fields) = status.as_object_mut() {
                    fields.remove("conditions");
                }
            }
            conditions => status["conditions"] = conditions.clone(),
        }
        status
    } else {
        let mut status = changed["status"].clone();
        if status.is_null() {
            status = json!({});
        }
        let decisions = |status: &Value| -> Vec<Value> {
            items(&status["conditions"])
                .iter()
                .filter(|condition| [APPROVED, DENIED].contains(&text(condition, &["type"])))
                .cloned()
                .collect()
        };
        let mut conditions: Vec<Value> = items(&status["conditions"])
            .iter()
            .filter(|condition| ![APPROVED, DENIED].contains(&text(condition, &["type"])))
            .cloned()
            .collect();
        let mut kept = decisions(old_status);
        kept.append(&mut conditions);
        status["conditions"] = kept.into();
        status
    };
    // Conditions get times when they first appear, and when they change.
    let now = now_timestamp();
    if let Some(Value::Array(conditions)) = status.get_mut("conditions") {
        for condition in conditions.iter_mut() {
            let previous = items(&old_status["conditions"])
                .iter()
                .find(|old| old["type"] == condition["type"])
                .cloned();
            let is_same = previous.as_ref().is_some_and(|previous| {
                previous["status"] == condition["status"]
                    && previous["reason"] == condition["reason"]
                    && previous["message"] == condition["message"]
            });
            for key in ["lastUpdateTime", "lastTransitionTime"] {
                if text(condition, &[key]).is_empty() {
                    let earlier = previous.as_ref().map(|previous| &previous[key]);
                    condition[key] = match earlier {
                        Some(time) if is_same && time.is_string() => time.clone(),
                        _ => now.clone().into(),
                    };
                }
            }
        }
        if conditions.is_empty()
            && let Some(fields) = status.as_object_mut()
        {
            fields.remove("conditions");
        }
    }
    status
}

/// Whether a write to `/approval` changes the decision, which needs the right to approve for the
/// signer.
pub(super) fn signer_name(request: &Value) -> &str {
    text(request, &["spec", "signerName"])
}

impl Registry {
    /// Deciding about a request needs the right to approve for its signer, and issuing a
    /// certificate the right to sign for it, as the admission plugins of upstream require.
    pub(super) fn check_signer_access(
        &self,
        part: Part,
        new: &Value,
        old: &Value,
    ) -> Result<(), ApiError> {
        let verb = match part {
            Part::Approval => "approve",
            Part::Status
                if new["status"]["certificate"] != old["status"]["certificate"]
                    || sorted_conditions(new) != sorted_conditions(old) =>
            {
                "sign"
            }
            _ => return Ok(()),
        };
        let signer = signer_name(new);
        if self.may_use_signer(verb, signer)? {
            return Ok(());
        }
        let user = &self.requester.identity.user;
        let detail = format!("user not permitted to {verb} requests with signerName {signer:?}");
        let mut error = ApiError::forbidden(
            &CERTIFICATE_SIGNING_REQUESTS,
            super::document::name(new),
            &detail,
        );
        error.message = format!("{} ({user})", error.message);
        Err(error)
    }

    /// Whether the user may act for the signer, by its name or for all signers of its domain.
    fn may_use_signer(&self, verb: &str, signer: &str) -> Result<bool, ApiError> {
        let domain = signer.split_once('/').map_or(signer, |(domain, _)| domain);
        let wildcard = format!("{domain}/*");
        for name in [signer, wildcard.as_str()] {
            let action = Action {
                verb: verb.to_owned(),
                target: Target::Resource {
                    group: GROUP.to_owned(),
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
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Publishing trust anchors for a signer needs the right to attest for it, as the admission
    /// plugin of upstream requires. Writes that change only what the garbage collector uses need
    /// nothing.
    pub(super) fn check_attest(&self, new: &Value, old: Option<&Value>) -> Result<(), ApiError> {
        let signer = text(new, &["spec", "signerName"]);
        let is_same = old.is_some_and(|old| without_gc_fields(old) == without_gc_fields(new));
        if signer.is_empty() || is_same || self.may_use_signer("attest", signer)? {
            return Ok(());
        }
        let detail = format!("user not permitted to attest for signerName {signer:?}");
        let name = super::document::name(new);
        Err(ApiError::forbidden(&CLUSTER_TRUST_BUNDLES, name, &detail))
    }

    /// Nobody gets a client certificate for the group that may do everything, as in upstream.
    pub(super) fn check_subject(&self, request: &Value) -> Result<(), ApiError> {
        if signer_name(request) != CLIENT_SIGNER {
            return Ok(());
        }
        let Ok(subject) = parse_request(&request["spec"]["request"]) else {
            // Validation says what is wrong.
            return Ok(());
        };
        if subject.organizations.iter().any(|group| group == MASTERS) {
            let detail =
                format!("use of {CLIENT_SIGNER} signer with {MASTERS} group is not allowed");
            let name = super::document::name(request);
            return Err(ApiError::forbidden(
                &CERTIFICATE_SIGNING_REQUESTS,
                name,
                &detail,
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn condition(kind: &str) -> Value {
        json!({"type": kind, "status": "True", "reason": "Test"})
    }

    #[test]
    fn decisions_need_the_approval_subresource() {
        let old = json!({"status": {"conditions": [condition(APPROVED)]}});
        let changed = json!({"status": {"conditions": [condition("Other")],
            "certificate": "Y2VydA=="}});
        let status = combine_status(&old, &changed, false);
        let kinds: Vec<_> = items(&status["conditions"])
            .iter()
            .map(|condition| text(condition, &["type"]).to_owned())
            .collect();
        assert_eq!(kinds, [APPROVED, "Other"]);
        assert_eq!(status["certificate"], "Y2VydA==");
        assert!(status["conditions"][1]["lastUpdateTime"].is_string());

        let changed = json!({"status": {"conditions": [condition(APPROVED), condition(DENIED)],
            "certificate": "Y2VydA=="}});
        let status = combine_status(&json!({}), &changed, true);
        assert_eq!(items(&status["conditions"]).len(), 2);
        assert!(status["certificate"].is_null());
    }

    #[test]
    fn decisions_and_certificates_stay() {
        let mut causes = Vec::new();
        let old = json!({"status": {"conditions": [condition(APPROVED)], "certificate": "YQ=="}});
        let new = json!({"status": {"conditions": [], "certificate": "Yg=="}});
        validate_status_update(&new, &old, &mut causes);
        let fields: Vec<_> = causes.iter().map(|cause| cause.field.as_str()).collect();
        assert_eq!(fields, ["status.certificate", "status.conditions"]);
    }

    #[test]
    fn signers_have_a_domain_and_a_path() {
        assert!(is_signer_name("example.com/e2e-abc"));
        assert!(is_signer_name(CLIENT_SIGNER));
        assert!(!is_signer_name("example.com"));
        assert!(!is_signer_name("localhost/signer"));
        assert!(!is_signer_name("example.com/"));
    }

    #[test]
    fn approved_and_denied_exclude_each_other() {
        let request = json!({"status": {"conditions": [condition(APPROVED), condition(DENIED)]}});
        let mut causes = Vec::new();
        conditions(&request, &mut causes);
        assert_eq!(causes.len(), 1);
    }

    fn request_pem(names: &[(rcgen::DnType, rcgen::DnValue)]) -> String {
        use base64::Engine;
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
        params.distinguished_name = rcgen::DistinguishedName::new();
        for (kind, value) in names {
            params.distinguished_name.push(kind.clone(), value.clone());
        }
        let key = rcgen::KeyPair::generate().expect("key");
        let pem = params.serialize_request(&key).expect("request").pem();
        base64::engine::general_purpose::STANDARD.encode(pem.expect("pem"))
    }

    #[test]
    fn subjects_are_read_in_one_way() {
        let both = request_pem(&[
            (rcgen::DnType::CommonName, "jane".into()),
            (rcgen::DnType::OrganizationName, "dev".into()),
        ]);
        let subject = parse_request(&both.into()).expect("valid");
        assert_eq!(subject.common_name, "jane");
        assert_eq!(subject.organizations, ["dev"]);
        // Readers that skip other string types would see another subject than readers that do not.
        let teletex = rcgen::string::TeletexString::try_from(MASTERS).expect("text");
        let teletex = request_pem(&[
            (rcgen::DnType::OrganizationName, "dev".into()),
            (
                rcgen::DnType::CustomDnType(vec![2, 5, 4, 11]),
                rcgen::DnValue::TeletexString(teletex),
            ),
        ]);
        assert!(parse_request(&teletex.into()).is_err());
    }

    struct Cluster {
        registry: Registry,
        _dir: tempfile::TempDir,
    }

    impl Cluster {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("create temp directory");
            let path = dir.path().join("kubelik.db");
            let store = crate::datastore::Store::open(&path).expect("open datastore");
            let registry = Registry::new(store).expect("create registry");
            Self {
                registry,
                _dir: dir,
            }
        }

        fn as_user(&self, user: &str) -> Registry {
            let requester = super::super::Requester {
                identity: std::sync::Arc::new(crate::auth::Identity::new(
                    user.to_owned(),
                    Vec::new(),
                )),
                authorizer: std::sync::Arc::default(),
                notes: crate::audit::Notes::default(),
                is_internal: false,
            };
            self.registry.for_client("test", requester)
        }

        fn grant(&self, user: &str, verb: &str) {
            let scope = |resource| super::super::Scope {
                resource,
                namespace: None,
            };
            let role = json!({"metadata": {"name": verb}, "rules": [{
                "apiGroups": [GROUP], "resources": ["signers"], "verbs": [verb],
                "resourceNames": ["kubernetes.io/*"],
            }]});
            let binding = json!({"metadata": {"name": verb},
                "roleRef": {"apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": verb},
                "subjects": [{"apiGroup": "rbac.authorization.k8s.io", "kind": "User", "name": user}]});
            let strict = super::super::FieldValidation::Strict;
            let roles = scope(&super::super::CLUSTER_ROLES);
            self.registry.create(&roles, role, strict).expect("role");
            let bindings = scope(&super::super::CLUSTER_ROLE_BINDINGS);
            self.registry
                .create(&bindings, binding, strict)
                .expect("binding");
        }
    }

    fn write(registry: &Registry, part: Part, patch: Value) -> Result<Value, ApiError> {
        let scope = super::super::Scope {
            resource: &CERTIFICATE_SIGNING_REQUESTS,
            namespace: None,
        };
        let merge = super::super::PatchType::Merge;
        let strict = super::super::FieldValidation::Strict;
        registry
            .patch(&scope, "a", part, merge, &patch, strict)
            .map(|written| written.object)
    }

    #[test]
    fn signers_decide_and_sign_with_permission() {
        let cluster = Cluster::new();
        let jane = cluster.as_user("jane");
        let scope = super::super::Scope {
            resource: &CERTIFICATE_SIGNING_REQUESTS,
            namespace: None,
        };
        let strict = super::super::FieldValidation::Strict;
        let request = |names: &[(rcgen::DnType, rcgen::DnValue)]| {
            json!({"metadata": {"name": "a"}, "spec": {
                "request": request_pem(names), "signerName": CLIENT_SIGNER,
                "usages": ["client auth"], "username": "root", "groups": ["system:masters"],
            }})
        };
        let masters = request(&[
            (rcgen::DnType::CommonName, "jane".into()),
            (rcgen::DnType::OrganizationName, MASTERS.into()),
        ]);
        let error = jane.create(&scope, masters, strict).expect_err("masters");
        assert_eq!(error.code, 403);
        let plain = request(&[(rcgen::DnType::CommonName, "jane".into())]);
        let created = jane.create(&scope, plain, strict).expect("create").object;
        assert_eq!(created["spec"]["username"], "jane");
        assert_eq!(created["spec"]["groups"], json!([]));

        // Updates keep the spec that the server set.
        let changed = json!({"spec": {"username": "root"}});
        let updated = write(&jane, Part::Main, changed).expect("update");
        assert_eq!(updated["spec"]["username"], "jane");

        let approve = json!({"status": {"conditions": [condition(APPROVED)]}});
        let error = write(&jane, Part::Approval, approve.clone()).expect_err("approve");
        assert_eq!(error.code, 403);
        cluster.grant("jane", "approve");
        let approved = write(&jane, Part::Approval, approve).expect("approve");
        assert!(has_condition(&approved, APPROVED));

        // Approval cannot issue, and status needs the right to sign.
        let issue = json!({"status": {"certificate": "Y2VydA=="}});
        let kept = write(&jane, Part::Approval, issue.clone()).expect("approval");
        assert!(kept["status"]["certificate"].is_null());
        let failed = json!({"status": {"conditions": [condition(APPROVED), condition(FAILED)]}});
        let error = write(&jane, Part::Status, failed).expect_err("sign");
        assert_eq!(error.code, 403);
        cluster.grant("jane", "sign");
        let error = write(&jane, Part::Status, issue).expect_err("not a certificate");
        assert_eq!(error.code, 422);
    }

    fn authority(name: &str) -> String {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        let key = rcgen::KeyPair::generate().expect("key");
        params.self_signed(&key).expect("certificate").pem()
    }

    #[test]
    fn trust_bundles_hold_authorities_of_their_signer() {
        let check = |name: &str, signer: &str, anchors: String| {
            let bundle = json!({"metadata": {"name": name},
                "spec": {"signerName": signer, "trustBundle": anchors}});
            let mut causes = Vec::new();
            validate_bundle(&bundle, &mut causes);
            causes
                .into_iter()
                .map(|cause| cause.field)
                .collect::<Vec<_>>()
        };
        let one = authority("one");
        assert!(check("example.com:signer:a", "example.com/signer", one.clone()).is_empty());
        assert!(check("plain", "", one.clone()).is_empty());
        assert_eq!(
            check("other:a", "example.com/signer", one.clone()),
            ["metadata.name"]
        );
        assert_eq!(check("a:b", "", one.clone()), ["metadata.name"]);
        assert_eq!(check("a", "", format!("{one}{one}")), ["spec.trustBundle"]);
        assert_eq!(check("a", "", String::new()), ["spec.trustBundle"]);
        let mut leaf = rcgen::CertificateParams::new(vec!["a.example".to_owned()]).expect("params");
        leaf.is_ca = rcgen::IsCa::ExplicitNoCa;
        let key = rcgen::KeyPair::generate().expect("key");
        let leaf = leaf.self_signed(&key).expect("certificate").pem();
        assert_eq!(check("a", "", leaf), ["spec.trustBundle"]);
        let headers = one.replacen("\n", "\nProc-Type: 4,ENCRYPTED\n", 1);
        assert_eq!(check("a", "", headers), ["spec.trustBundle"]);
    }

    #[test]
    fn publishing_anchors_of_a_signer_needs_the_right_to_attest() {
        let cluster = Cluster::new();
        let jane = cluster.as_user("jane");
        let scope = super::super::Scope {
            resource: &CLUSTER_TRUST_BUNDLES,
            namespace: None,
        };
        let strict = super::super::FieldValidation::Strict;
        let bundle = json!({"metadata": {"name": "kubernetes.io:x:a"},
            "spec": {"signerName": "kubernetes.io/x", "trustBundle": authority("a")}});
        let error = jane
            .create(&scope, bundle.clone(), strict)
            .expect_err("attest");
        assert_eq!(error.code, 403);
        // Invalid objects are refused before access is checked, as in upstream.
        let mut invalid = bundle.clone();
        invalid["spec"]["trustBundle"] = "nothing".into();
        let error = jane.create(&scope, invalid, strict).expect_err("invalid");
        assert_eq!(error.code, 422);
        cluster
            .registry
            .create(&scope, bundle, strict)
            .expect("create");
        let merge = super::super::PatchType::Merge;
        let relabel = json!({"metadata": {"labels": {"live": "true"}}});
        let name = "kubernetes.io:x:a";
        let error = jane
            .patch(&scope, name, Part::Main, merge, &relabel, strict)
            .expect_err("labels");
        assert_eq!(error.code, 403);
        let finalizer = json!({"metadata": {"finalizers": ["example.com/keep"]}});
        jane.patch(&scope, name, Part::Main, merge, &finalizer, strict)
            .expect("finalizers");
        cluster.grant("jane", "attest");
        jane.patch(&scope, name, Part::Main, merge, &relabel, strict)
            .expect("labels with attest");
        let signer = json!({"spec": {"signerName": "kubernetes.io/y"}});
        let error = jane
            .patch(&scope, name, Part::Main, merge, &signer, strict)
            .expect_err("immutable");
        assert_eq!(error.code, 422);
    }
}
