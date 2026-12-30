//! Certificates for Pods: for each `podCertificate` source of a projected volume, the agent makes a
//! key, asks the signer for a certificate with a `PodCertificateRequest`, and writes both into the
//! volume once the signer issued it. It asks again with a new key when the signer says so.
//!
//! What the agent knows about a source is in a file in the directory of the Pod on the host, so that
//! keys survive restarts of the agent and never reach the API.

use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tracing::{debug, warn};

use crate::api::document::{at, format_time, items, parse_timestamp, text};
use crate::api::pod_certificates::{DENIED, FAILED, ISSUED};
use crate::api::{
    ApiError, DeleteOptions, FieldValidation, NODES, POD_CERTIFICATE_REQUESTS, Registry,
    SERVICE_ACCOUNTS, Scope,
};

/// The `podCertificate` sources of a Pod, with a name for each that stays the same.
pub(super) fn sources(pod: &Value) -> impl Iterator<Item = (String, &Value)> {
    items(at(pod, &["spec", "volumes"]))
        .iter()
        .flat_map(|volume| {
            let sources = items(at(volume, &["projected", "sources"]));
            sources
                .iter()
                .enumerate()
                .map(move |(index, source)| (volume, index, source))
        })
        .filter(|(_, _, source)| !source["podCertificate"].is_null())
        .map(|(volume, index, source)| {
            let name = format!("{}-{index}", text(volume, &["name"]));
            (name, &source["podCertificate"])
        })
}

/// Where the agent keeps what it knows about a source.
fn state_file(directory: &Path, name: &str) -> PathBuf {
    directory.join("certificates").join(format!("{name}.json"))
}

fn read_state(path: &Path) -> Value {
    fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_else(|| json!({}))
}

fn write_state(path: &Path, state: &Value) -> io::Result<()> {
    let parent = path.parent().unwrap_or(path);
    fs::create_dir_all(parent)?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    let temporary = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    io::Write::write_all(
        &mut file,
        &serde_json::to_vec(state).map_err(io::Error::other)?,
    )?;
    file.sync_all()?;
    fs::rename(temporary, path)
}

/// How long a signer has to answer before the agent asks again.
const ANSWER_TIME: Duration = Duration::minutes(15);
/// How long the agent waits after a refusal, or after a request disappeared.
const RETRY_TIME: Duration = Duration::minutes(5);
/// The shortest time between two requests for a source after an issued certificate.
const MIN_REFRESH: Duration = Duration::minutes(10);

/// Ask for the certificates that the Pod needs, and collect the ones that signers issued. A
/// problem with one source does not hold up the others: it is kept for the volume to report, and
/// the agent tries again later.
pub(super) fn request(registry: &Registry, pod: &Value, directory: &Path, now: OffsetDateTime) {
    for (name, source) in sources(pod) {
        let path = state_file(directory, &name);
        let mut state = read_state(&path);
        let before = state.clone();
        if let Err(error) = advance(registry, pod, source, &path, &mut state, now) {
            debug!("cannot get the certificate {name}: {}", error.message);
            // Not answered yet, for example because the API is busy: the next sync tries again.
            if error.code < 500 && error.code != 429 {
                let pending = &state["pending"];
                remove(
                    registry,
                    pod,
                    text(pending, &["request"]),
                    text(pending, &["uid"]),
                );
                state["pending"] = Value::Null;
                state["decision"] =
                    format!("cannot ask for a certificate: {}", error.message).into();
                state["retryAt"] = format_time(now + RETRY_TIME).into();
            }
        }
        if state != before
            && let Err(error) = write_state(&path, &state)
        {
            warn!("cannot keep the state of the certificate {name}: {error}");
        }
    }
}

fn advance(
    registry: &Registry,
    pod: &Value,
    source: &Value,
    path: &Path,
    state: &mut Value,
    now: OffsetDateTime,
) -> Result<(), ApiError> {
    follow(registry, pod, state, now)?;
    let next = [
        parse_timestamp(text(state, &["current", "refreshAt"])),
        parse_timestamp(text(state, &["retryAt"])),
    ]
    .into_iter()
    .flatten()
    .max();
    if state["pending"].is_null() && next.is_none_or(|next| next <= now) {
        let key = generate(text(source, &["keyType"])).map_err(local)?;
        state["pending"] = json!({"key": key.serialize_pem(), "request": request_name(pod)});
        // First the key and the name, so that a restart finds the request.
        write_state(path, state).map_err(|error| ApiError::internal(&error))?;
    }
    if !state["pending"].is_null() && text(state, &["pending", "uid"]).is_empty() {
        let uid = create(registry, pod, source, &state["pending"])?;
        state["pending"]["uid"] = uid.into();
        state["pending"]["createdAt"] = format_time(now).into();
    }
    Ok(())
}

/// A problem of the agent itself, which repeating does not solve.
fn local(error: rcgen::Error) -> ApiError {
    ApiError::bad_request(format!("cannot make the key: {error}"))
}

/// The paths of the files of a source.
pub(super) fn paths(source: &Value) -> impl Iterator<Item = &str> {
    ["credentialBundlePath", "keyPath", "certificateChainPath"]
        .into_iter()
        .map(|field| text(source, &[field]))
        .filter(|path| !path.is_empty())
}

/// A name for a new request, which the agent chooses itself.
fn request_name(pod: &Value) -> String {
    let name = text(pod, &["metadata", "name"]);
    let prefix: String = name.chars().take(40).collect();
    let prefix = prefix.trim_end_matches(['-', '.']);
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
    format!("{prefix}-{suffix}")
}

fn scope(pod: &Value) -> Scope {
    Scope {
        resource: &POD_CERTIFICATE_REQUESTS,
        namespace: Some(text(pod, &["metadata", "namespace"]).to_owned()),
    }
}

/// Remove a request of the agent. It may be gone already.
fn remove(registry: &Registry, pod: &Value, name: &str, uid: &str) {
    if name.is_empty() {
        return;
    }
    let options = DeleteOptions {
        uid: Some(uid.to_owned()).filter(|uid| !uid.is_empty()),
        ..DeleteOptions::default()
    };
    let _ = registry.delete(&scope(pod), name, &options);
}

/// Take the answer of the signer to the pending request.
fn follow(
    registry: &Registry,
    pod: &Value,
    state: &mut Value,
    now: OffsetDateTime,
) -> Result<(), ApiError> {
    let pending = state["pending"].clone();
    let (request_name, uid) = (text(&pending, &["request"]), text(&pending, &["uid"]));
    if uid.is_empty() {
        return Ok(());
    }
    let retry = |state: &mut Value, message: String| {
        state["pending"] = Value::Null;
        state["decision"] = message.into();
        state["retryAt"] = format_time(now + RETRY_TIME).into();
    };
    let request = match registry.get(&scope(pod), request_name) {
        Ok(request) if text(&request, &["metadata", "uid"]) == uid => request,
        // Somebody removed or replaced it, so the agent asks again later.
        Ok(_) => {
            retry(state, format!("the request {request_name} was replaced"));
            return Ok(());
        }
        Err(error) if error.code == 404 => {
            retry(state, format!("the request {request_name} was removed"));
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let conditions = items(at(&request, &["status", "conditions"]));
    let decision = conditions.iter().find(|condition| {
        [ISSUED, DENIED, FAILED].contains(&text(condition, &["type"]))
            && condition["status"] == "True"
    });
    let signer = text(&request, &["spec", "signerName"]);
    let Some(decision) = decision else {
        let created = parse_timestamp(text(&pending, &["createdAt"]));
        if created.is_some_and(|created| created + ANSWER_TIME <= now) {
            remove(registry, pod, request_name, uid);
            state["pending"] = Value::Null;
            state["decision"] = format!("the signer {signer} did not answer").into();
            state["retryAt"] = Value::Null;
        }
        return Ok(());
    };
    let status = &request["status"];
    let key = text(&pending, &["key"]);
    if decision["type"] == ISSUED {
        let chain = text(status, &["certificateChain"]);
        if !is_for_key(chain, key) {
            remove(registry, pod, request_name, uid);
            retry(
                state,
                format!("the signer {signer} issued a certificate for another key"),
            );
            return Ok(());
        }
        let previous = &state["current"];
        remove(
            registry,
            pod,
            text(previous, &["request"]),
            text(previous, &["uid"]),
        );
        // Not at once again, unless the certificate is about to expire.
        let refresh = parse_timestamp(text(status, &["beginRefreshAt"]));
        let refresh = refresh.map_or(now + MIN_REFRESH, |refresh| refresh.max(now + MIN_REFRESH));
        let expiry = parse_timestamp(text(status, &["notAfter"]));
        // A little later at least, so that short certificates do not lead to a request per sync.
        let soonest = now + Duration::minutes(1);
        let refresh = expiry.map_or(refresh, |expiry| {
            refresh.min(expiry - MIN_REFRESH).max(soonest)
        });
        state["current"] = json!({
            "key": key,
            "certificateChain": chain,
            "notAfter": status["notAfter"],
            "refreshAt": format_time(refresh),
            "request": request_name,
            "uid": uid,
        });
        state["pending"] = Value::Null;
        state["decision"] = Value::Null;
        state["retryAt"] = Value::Null;
    } else {
        let verb = if decision["type"] == DENIED {
            "denied the request"
        } else {
            "failed"
        };
        let message = format!(
            "the signer {signer} {verb}: {}: {}",
            text(decision, &["reason"]),
            text(decision, &["message"]),
        );
        remove(registry, pod, request_name, uid);
        retry(state, message);
    }
    Ok(())
}

/// Whether the first certificate of a chain is for the key, so that nobody else's certificate ends
/// up with the key of the Pod.
fn is_for_key(chain: &str, key: &str) -> bool {
    use rcgen::PublicKeyData;
    let Ok(key) = rcgen::KeyPair::from_pem(key) else {
        return false;
    };
    let Some(Ok(pem)) = x509_parser::pem::Pem::iter_from_buffer(chain.as_bytes()).next() else {
        return false;
    };
    pem.parse_x509()
        .is_ok_and(|certificate| certificate.public_key().raw == key.subject_public_key_info())
}

/// Whether a request is one that the agent made for the Pod and the key.
fn is_own(request: &Value, pod: &Value, key: &rcgen::KeyPair) -> bool {
    use rcgen::PublicKeyData;
    use x509_parser::prelude::FromDer;
    let owners = items(at(request, &["metadata", "ownerReferences"]));
    let is_owned = owners
        .iter()
        .any(|owner| owner["uid"] == pod["metadata"]["uid"]);
    let stub = STANDARD
        .decode(text(request, &["spec", "stubPKCS10Request"]))
        .unwrap_or_default();
    let is_for_key = x509_parser::certification_request::X509CertificationRequest::from_der(&stub)
        .is_ok_and(|(_, stub)| {
            stub.certification_request_info.subject_pki.raw == key.subject_public_key_info()
        });
    is_owned && is_for_key
}

/// Ask for a certificate for the pending key. Returns the UID of the request.
fn create(
    registry: &Registry,
    pod: &Value,
    source: &Value,
    pending: &Value,
) -> Result<String, ApiError> {
    let key = rcgen::KeyPair::from_pem(text(pending, &["key"])).map_err(local)?;
    let mut params = rcgen::CertificateParams::default();
    params.distinguished_name = rcgen::DistinguishedName::new();
    let stub = params.serialize_request(&key).map_err(local)?;
    let namespace = text(pod, &["metadata", "namespace"]).to_owned();
    let account_name = text(pod, &["spec", "serviceAccountName"]);
    let account = registry.get(
        &Scope {
            resource: &SERVICE_ACCOUNTS,
            namespace: Some(namespace.clone()),
        },
        account_name,
    )?;
    let node_name = text(pod, &["spec", "nodeName"]);
    let node = registry.get(
        &Scope {
            resource: &NODES,
            namespace: None,
        },
        node_name,
    )?;
    let metadata = &pod["metadata"];
    let mut spec = json!({
        "signerName": source["signerName"],
        "podName": metadata["name"],
        "podUID": metadata["uid"],
        "serviceAccountName": account_name,
        "serviceAccountUID": account["metadata"]["uid"],
        "nodeName": node_name,
        "nodeUID": node["metadata"]["uid"],
        "stubPKCS10Request": STANDARD.encode(stub.der()),
    });
    for field in ["maxExpirationSeconds", "userAnnotations"] {
        if !source[field].is_null() {
            let name = match field {
                "userAnnotations" => "unverifiedUserAnnotations",
                field => field,
            };
            spec[name] = source[field].clone();
        }
    }
    let name = text(pending, &["request"]);
    let request = json!({
        "apiVersion": "certificates.k8s.io/v1",
        "kind": "PodCertificateRequest",
        "metadata": {
            "name": name,
            "namespace": namespace,
            // The requests go with the Pod.
            "ownerReferences": [{
                "apiVersion": "v1",
                "kind": "Pod",
                "name": metadata["name"],
                "uid": metadata["uid"],
            }],
        },
        "spec": spec,
    });
    let created = match registry.create(&scope(pod), request, FieldValidation::Strict) {
        Ok(created) => created.object,
        // Made before a restart of the agent, if it is for the Pod and the key.
        Err(error) if error.code == 409 => {
            let existing = registry.get(&scope(pod), name)?;
            if !is_own(&existing, pod, &key) {
                let detail = format!("the request {name} was made by somebody else");
                return Err(ApiError::conflict(&POD_CERTIFICATE_REQUESTS, name, &detail));
            }
            existing
        }
        Err(error) => return Err(error),
    };
    Ok(text(&created, &["metadata", "uid"]).to_owned())
}

fn generate(kind: &str) -> Result<rcgen::KeyPair, rcgen::Error> {
    use rcgen::{KeyPair, RsaKeySize};
    match kind {
        "RSA3072" => KeyPair::generate_rsa_for(&rcgen::PKCS_RSA_SHA256, RsaKeySize::_3072),
        "RSA4096" => KeyPair::generate_rsa_for(&rcgen::PKCS_RSA_SHA256, RsaKeySize::_4096),
        "ECDSAP384" => KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384),
        "ECDSAP521" => KeyPair::generate_for(&rcgen::PKCS_ECDSA_P521_SHA512),
        "ED25519" => KeyPair::generate_for(&rcgen::PKCS_ED25519),
        _ => KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256),
    }
}

/// The files of an issued certificate: the paths in the source, with their contents.
pub(super) fn files(
    directory: &Path,
    name: &str,
    source: &Value,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let state = read_state(&state_file(directory, name));
    let current = &state["current"];
    let expiry = parse_timestamp(text(current, &["notAfter"]));
    if current.is_null() || expiry.is_some_and(|expiry| expiry <= OffsetDateTime::now_utc()) {
        let signer = text(source, &["signerName"]);
        return Err(match text(&state, &["decision"]) {
            "" => format!("waiting for a certificate from the signer {signer}"),
            decision => decision.to_owned(),
        });
    }
    let key = text(current, &["key"]);
    // Only the certificates, without what is between and in front of them.
    let chain: String = pem_blocks(text(current, &["certificateChain"])).concat();
    let mut files = Vec::new();
    for (field, contents) in [
        ("credentialBundlePath", format!("{key}{chain}")),
        ("keyPath", key.to_owned()),
        ("certificateChainPath", chain.clone()),
    ] {
        let path = text(source, &[field]);
        if !path.is_empty() {
            files.push((path.to_owned(), contents.into_bytes()));
        }
    }
    Ok(files)
}

fn pem_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut block: Option<String> = None;
    for line in text.lines() {
        if line.starts_with("-----BEGIN ") {
            block = Some(String::new());
        }
        if let Some(block) = &mut block
            && (line.starts_with("-----") || !line.contains(':'))
        {
            block.push_str(line.trim_end());
            block.push('\n');
        }
        if line.starts_with("-----END ")
            && let Some(done) = block.take()
        {
            blocks.push(done);
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issued_certificates_are_written_with_their_key() {
        let directory = tempfile::tempdir().expect("directory");
        let source = json!({"signerName": "example.com/x", "credentialBundlePath": "bundle.pem",
            "keyPath": "key.pem", "certificateChainPath": "chain.pem"});
        let waiting = files(directory.path(), "tls-0", &source).expect_err("waiting");
        assert!(waiting.contains("waiting"), "{waiting}");
        let chain = "junk\n-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let state = json!({"current": {"key": "KEY\n", "certificateChain": chain}});
        write_state(&state_file(directory.path(), "tls-0"), &state).expect("write");
        let written = files(directory.path(), "tls-0", &source).expect("files");
        let block = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        assert_eq!(
            written,
            [
                (
                    "bundle.pem".to_owned(),
                    format!("KEY\n{block}").into_bytes()
                ),
                ("key.pem".to_owned(), b"KEY\n".to_vec()),
                ("chain.pem".to_owned(), block.as_bytes().to_vec()),
            ]
        );
        let mode = fs::metadata(state_file(directory.path(), "tls-0")).expect("state");
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn every_key_type_can_be_made() {
        for kind in crate::api::pod_certificates::KEY_TYPES {
            let key = generate(kind).expect(kind);
            assert!(
                key.serialize_pem()
                    .starts_with("-----BEGIN PRIVATE KEY-----"),
                "{kind}"
            );
        }
    }

    #[test]
    fn requests_for_every_key_type_are_valid() {
        for kind in crate::api::pod_certificates::KEY_TYPES {
            let cluster = Cluster::new();
            let source = json!({"signerName": "example.com/x", "keyType": kind,
                "credentialBundlePath": "b.pem"});
            let pod = cluster.pod(&source);
            let now = OffsetDateTime::now_utc();
            request(&cluster.registry, &pod, cluster.directory(), now);
            assert_eq!(cluster.requests().len(), 1, "{kind}");
            let state = read_state(&state_file(cluster.directory(), "tls-0"));
            assert!(state["decision"].is_null(), "{kind}: {}", state["decision"]);
        }
    }

    struct Cluster {
        registry: Registry,
        dir: tempfile::TempDir,
    }

    impl Cluster {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("directory");
            let path = dir.path().join("kubelik.db");
            let store = crate::datastore::Store::open(&path).expect("store");
            let registry = Registry::new(store).expect("registry");
            let create = |resource, namespace: Option<&str>, document: Value| {
                let scope = Scope {
                    resource,
                    namespace: namespace.map(str::to_owned),
                };
                registry
                    .create(&scope, document, FieldValidation::Strict)
                    .expect("create");
            };
            create(&NODES, None, json!({"metadata": {"name": "node-1"}}));
            let account = json!({"metadata": {"name": "default"}});
            if registry
                .get(
                    &Scope {
                        resource: &SERVICE_ACCOUNTS,
                        namespace: Some("default".to_owned()),
                    },
                    "default",
                )
                .is_err()
            {
                create(&SERVICE_ACCOUNTS, Some("default"), account);
            }
            Self { registry, dir }
        }

        fn directory(&self) -> &Path {
            self.dir.path()
        }

        fn pod(&self, source: &Value) -> Value {
            json!({
                "metadata": {"name": "web", "namespace": "default", "uid": "pod-1"},
                "spec": {"serviceAccountName": "default", "nodeName": "node-1", "volumes": [
                    {"name": "tls", "projected": {"sources": [{"podCertificate": source}]}},
                ]},
            })
        }

        fn requests(&self) -> Vec<Value> {
            let scope = Scope {
                resource: &POD_CERTIFICATE_REQUESTS,
                namespace: Some("default".to_owned()),
            };
            let filter = crate::api::Filter::default();
            self.registry.list(&scope, &filter).expect("list").0
        }

        /// Answer the only pending request: issue a certificate for its key, or decide otherwise.
        fn answer(&self, kind: &str, now: OffsetDateTime) {
            let state = read_state(&state_file(self.directory(), "tls-0"));
            let name = text(&state, &["pending", "request"]);
            let key = rcgen::KeyPair::from_pem(text(&state, &["pending", "key"])).expect("key");
            let time = |offset: Duration| crate::api::document::format_time(now + offset);
            let condition = json!({"type": kind, "status": "True", "reason": "Test",
                "lastTransitionTime": time(Duration::ZERO)});
            let status = if kind == ISSUED {
                let mut params =
                    rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
                params.not_before = now;
                params.not_after = now + Duration::hours(2);
                let chain = params.self_signed(&key).expect("certificate").pem();
                json!({"certificateChain": chain, "notBefore": time(Duration::ZERO),
                    "beginRefreshAt": time(Duration::hours(1)), "notAfter": time(Duration::hours(2)),
                    "conditions": [condition]})
            } else {
                json!({"conditions": [condition]})
            };
            let scope = Scope {
                resource: &POD_CERTIFICATE_REQUESTS,
                namespace: Some("default".to_owned()),
            };
            self.registry
                .patch(
                    &scope,
                    name,
                    crate::api::Part::Status,
                    crate::api::PatchType::Merge,
                    &json!({"status": status}),
                    FieldValidation::Strict,
                )
                .expect("answer");
        }
    }

    #[test]
    fn certificates_are_asked_for_taken_and_renewed() {
        let cluster = Cluster::new();
        let source = json!({"signerName": "example.com/x", "keyType": "ECDSAP256",
            "credentialBundlePath": "b.pem"});
        let pod = cluster.pod(&source);
        let dir = cluster.directory();
        let mut now = OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .expect("time");
        let step = |now: OffsetDateTime| request(&cluster.registry, &pod, dir, now);
        step(now);
        step(now);
        assert_eq!(cluster.requests().len(), 1, "one request at a time");
        assert!(files(dir, "tls-0", &source).is_err());

        cluster.answer(ISSUED, now);
        step(now);
        let written = files(dir, "tls-0", &source).expect("files");
        let bundle = String::from_utf8(written[0].1.clone()).expect("text");
        assert!(bundle.starts_with("-----BEGIN PRIVATE KEY-----"));
        assert!(bundle.contains("-----BEGIN CERTIFICATE-----"));
        assert_eq!(cluster.requests().len(), 1);

        // At the time that the signer said, a new key and request; the old one goes when it is issued.
        now += Duration::minutes(61);
        step(now);
        assert_eq!(cluster.requests().len(), 2);
        cluster.answer(ISSUED, now);
        step(now);
        assert_eq!(cluster.requests().len(), 1);

        // A refusal keeps the certificate, and the agent asks again later.
        now += Duration::minutes(61);
        step(now);
        cluster.answer(DENIED, now);
        step(now);
        assert!(
            cluster.requests().len() == 1,
            "the denied request is removed"
        );
        assert!(files(dir, "tls-0", &source).is_ok());
        step(now + Duration::minutes(1));
        let state = read_state(&state_file(dir, "tls-0"));
        assert!(state["pending"].is_null(), "no new request at once");
        step(now + RETRY_TIME);
        let state = read_state(&state_file(dir, "tls-0"));
        assert!(!state["pending"].is_null(), "a new request later");
    }

    #[test]
    fn requests_that_disappear_are_made_again_later() {
        let cluster = Cluster::new();
        let source = json!({"signerName": "example.com/x", "keyType": "ED25519",
            "keyPath": "k.pem", "certificateChainPath": "c.pem"});
        let pod = cluster.pod(&source);
        let dir = cluster.directory();
        let now = OffsetDateTime::now_utc();
        request(&cluster.registry, &pod, dir, now);
        let name = text(&cluster.requests()[0], &["metadata", "name"]).to_owned();
        let scope = Scope {
            resource: &POD_CERTIFICATE_REQUESTS,
            namespace: Some("default".to_owned()),
        };
        cluster
            .registry
            .delete(&scope, &name, &DeleteOptions::default())
            .expect("delete");
        request(&cluster.registry, &pod, dir, now);
        assert!(cluster.requests().is_empty());
        let message = files(dir, "tls-0", &source).expect_err("removed");
        assert!(message.contains("removed"), "{message}");
        request(&cluster.registry, &pod, dir, now + RETRY_TIME);
        assert_eq!(cluster.requests().len(), 1);
        // A signer that never answers gets another request.
        let later = now + RETRY_TIME + ANSWER_TIME;
        request(&cluster.registry, &pod, dir, later);
        request(&cluster.registry, &pod, dir, later);
        let requests = cluster.requests();
        assert_eq!(requests.len(), 1);
        assert_ne!(text(&requests[0], &["metadata", "name"]), name);
    }

    #[test]
    fn a_failing_source_waits_and_does_not_hold_up_others() {
        let cluster = Cluster::new();
        let good = json!({"signerName": "example.com/x", "keyType": "ECDSAP256",
            "credentialBundlePath": "b.pem"});
        // The API refuses this one: the lifetime is too short.
        let bad = json!({"signerName": "example.com/x", "keyType": "ECDSAP256",
            "credentialBundlePath": "b.pem", "maxExpirationSeconds": 60});
        let mut pod = cluster.pod(&bad);
        pod["spec"]["volumes"][0]["projected"]["sources"]
            .as_array_mut()
            .expect("sources")
            .push(json!({"podCertificate": good}));
        let dir = cluster.directory();
        let now = OffsetDateTime::now_utc();
        request(&cluster.registry, &pod, dir, now);
        assert_eq!(cluster.requests().len(), 1, "the good source asked");
        let message = files(dir, "tls-0", &bad).expect_err("refused");
        assert!(message.contains("cannot ask"), "{message}");
        request(&cluster.registry, &pod, dir, now + Duration::minutes(1));
        let state = read_state(&state_file(dir, "tls-0"));
        assert!(state["pending"].is_null(), "no retry at once");
    }
}
