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
use time::OffsetDateTime;

use crate::api::document::{at, items, parse_timestamp, text};
use crate::api::pod_certificates::{DENIED, FAILED, ISSUED};
use crate::api::{
    ApiError, FieldValidation, NODES, POD_CERTIFICATE_REQUESTS, Registry, SERVICE_ACCOUNTS, Scope,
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

/// Ask for the certificates that the Pod needs, and collect the ones that signers issued.
pub(super) fn request(
    registry: &Registry,
    pod: &Value,
    directory: &Path,
    now: OffsetDateTime,
) -> Result<(), ApiError> {
    for (name, source) in sources(pod) {
        let path = state_file(directory, &name);
        let mut state = read_state(&path);
        let before = state.clone();
        follow(registry, pod, &mut state)?;
        let refresh = parse_timestamp(text(&state, &["current", "beginRefreshAt"]));
        let wants_new = state["pending"].is_null()
            && state["decision"].is_null()
            && refresh.is_none_or(|refresh| refresh <= now);
        if wants_new {
            let (key, request) = new_request(registry, pod, source)?;
            state["pending"] = json!({"key": key, "request": request});
        }
        if state != before {
            write_state(&path, &state).map_err(|error| ApiError::internal(&error))?;
        }
    }
    Ok(())
}

/// Take the answer of the signer to the pending request.
fn follow(registry: &Registry, pod: &Value, state: &mut Value) -> Result<(), ApiError> {
    let request_name = text(state, &["pending", "request"]).to_owned();
    if request_name.is_empty() {
        return Ok(());
    }
    let scope = Scope {
        resource: &POD_CERTIFICATE_REQUESTS,
        namespace: Some(text(pod, &["metadata", "namespace"]).to_owned()),
    };
    let request = match registry.get(&scope, &request_name) {
        Ok(request) => request,
        // Somebody removed it, so the agent asks again.
        Err(error) if error.code == 404 => {
            state["pending"] = Value::Null;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let conditions = items(at(&request, &["status", "conditions"]));
    let decision = conditions.iter().find(|condition| {
        [ISSUED, DENIED, FAILED].contains(&text(condition, &["type"]))
            && condition["status"] == "True"
    });
    let Some(decision) = decision else {
        return Ok(());
    };
    let status = &request["status"];
    if decision["type"] == ISSUED {
        state["current"] = json!({
            "key": state["pending"]["key"],
            "certificateChain": status["certificateChain"],
            "beginRefreshAt": status["beginRefreshAt"],
            "notAfter": status["notAfter"],
        });
        state["decision"] = Value::Null;
    } else {
        // The agent does not ask again, because the signer would answer in the same way.
        state["decision"] = format!(
            "the signer {} {}: {}: {}",
            text(&request, &["spec", "signerName"]),
            if decision["type"] == DENIED {
                "denied the request"
            } else {
                "failed"
            },
            text(decision, &["reason"]),
            text(decision, &["message"]),
        )
        .into();
    }
    state["pending"] = Value::Null;
    Ok(())
}

/// Make a key and ask for a certificate. Returns the key in PEM and the name of the request.
fn new_request(
    registry: &Registry,
    pod: &Value,
    source: &Value,
) -> Result<(String, String), ApiError> {
    let key = generate(text(source, &["keyType"])).map_err(|error| ApiError::internal(&error))?;
    let mut params = rcgen::CertificateParams::default();
    params.distinguished_name = rcgen::DistinguishedName::new();
    let stub = params
        .serialize_request(&key)
        .map_err(|error| ApiError::internal(&error))?;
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
    let request = json!({
        "apiVersion": "certificates.k8s.io/v1",
        "kind": "PodCertificateRequest",
        "metadata": {
            "generateName": format!("{}-", text(metadata, &["name"])),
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
    let scope = Scope {
        resource: &POD_CERTIFICATE_REQUESTS,
        namespace: Some(namespace),
    };
    let created = registry.create(&scope, request, FieldValidation::Strict)?;
    let name = text(&created.object, &["metadata", "name"]).to_owned();
    Ok((key.serialize_pem(), name))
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
    if current.is_null() {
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
}
