use std::collections::BTreeSet;
use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use kubelik::kubeconfig;
use kubelik::pki::{Pki, PkiError, ensure};
use serde_json::Value;
use tempfile::TempDir;
use time::{Duration, OffsetDateTime};
use x509_parser::pem::parse_x509_pem;

const ALL: [&str; 6] = [
    "ca",
    "apiserver",
    "admin",
    "node",
    "front-proxy-ca",
    "front-proxy-client",
];
const LOOPBACK: &str = "127.0.0.1";

fn tempdir() -> TempDir {
    tempfile::tempdir().expect("create temp directory")
}

fn start() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("timestamp")
}

fn address(text: &str) -> IpAddr {
    text.parse().expect("address")
}

fn ensure_at(directory: &Path, now: OffsetDateTime) -> Pki {
    ensure(directory, "node-1", address(LOOPBACK), now).expect("ensure certificates")
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

struct Details {
    subject: String,
    names: BTreeSet<String>,
    not_after: OffsetDateTime,
    client: bool,
    server: bool,
}

/// Check the signature against the authority and return the contents.
fn details(certificate: &str, ca: &str) -> Details {
    let (_, ca) = parse_x509_pem(ca.as_bytes()).expect("CA PEM");
    let ca = ca.parse_x509().expect("CA certificate");
    let (_, pem) = parse_x509_pem(certificate.as_bytes()).expect("PEM");
    let certificate = pem.parse_x509().expect("certificate");
    certificate
        .verify_signature(Some(ca.public_key()))
        .expect("signed by the authority");
    assert_eq!(certificate.issuer(), ca.subject());
    assert!(!certificate.is_ca());
    let usage = certificate
        .extended_key_usage()
        .expect("extended key usage")
        .expect("extended key usage")
        .value;
    Details {
        subject: certificate.subject().to_string(),
        names: certificate
            .subject_alternative_name()
            .expect("names")
            .map(|names| {
                let names = names.value.general_names.iter();
                names.map(|name| name.to_string()).collect()
            })
            .unwrap_or_default(),
        not_after: certificate.validity().not_after.to_datetime(),
        client: usage.client_auth,
        server: usage.server_auth,
    }
}

#[test]
fn first_start_creates_certificates_with_the_right_identities() {
    let dir = tempdir();
    let directory = dir.path().join("state/pki");
    let pki = ensure(&directory, "node-1", address("192.0.2.7"), start()).expect("ensure");
    assert_eq!(pki.issued, ALL);

    let server = details(&pki.server.certificate, &pki.ca_certificate);
    assert!(server.server && !server.client);
    for name in [
        "DNSName(localhost)",
        "DNSName(node-1)",
        "DNSName(kubernetes.default.svc)",
        "IPAddress(7f:00:00:01)",
        "IPAddress(c0:00:02:07)",
    ] {
        assert!(server.names.contains(name), "{name}: {:?}", server.names);
    }

    let admin = details(&pki.admin.certificate, &pki.ca_certificate);
    assert!(admin.client && !admin.server);
    assert_eq!(admin.subject, "CN=kubelik-admin, O=system:masters");
    let node = details(&pki.node.certificate, &pki.ca_certificate);
    assert!(node.client && !node.server);
    assert_eq!(node.subject, "CN=system:node:node-1, O=system:nodes");

    assert_eq!(mode(&directory), 0o700);
    for name in ALL {
        assert_eq!(mode(&directory.join(format!("{name}.key"))), 0o600);
        assert_eq!(mode(&directory.join(format!("{name}.crt"))), 0o644);
    }
    assert!(!format!("{pki:?}").contains("PRIVATE KEY"));
}

#[test]
fn later_starts_keep_valid_certificates() {
    let dir = tempdir();
    let first = ensure_at(dir.path(), start());
    let second = ensure_at(dir.path(), start() + Duration::days(300));
    assert!(second.issued.is_empty());
    assert_eq!(
        (second.server, second.admin, second.node),
        (first.server, first.admin, first.node)
    );
}

#[test]
fn certificates_for_another_purpose_are_replaced() {
    use rcgen::{
        CertificateParams, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair, KeyUsagePurpose,
    };
    let dir = tempdir();
    ensure_at(dir.path(), start());
    let read = |name: &str| fs::read_to_string(dir.path().join(name)).expect("read");
    let ca_key = KeyPair::from_pem(&read("ca.key")).expect("key");
    let issuer = Issuer::from_ca_cert_pem(&read("ca.crt"), ca_key).expect("issuer");
    let key = KeyPair::from_pem(&read("admin.key")).expect("key");
    let client = ExtendedKeyUsagePurpose::ClientAuth;
    let server = ExtendedKeyUsagePurpose::ServerAuth;
    for (key_usage, usages, is_kept) in [
        (
            KeyUsagePurpose::DigitalSignature,
            vec![client.clone()],
            true,
        ),
        (
            KeyUsagePurpose::DigitalSignature,
            vec![server.clone()],
            false,
        ),
        (
            KeyUsagePurpose::DigitalSignature,
            vec![client.clone(), server],
            false,
        ),
        (KeyUsagePurpose::DigitalSignature, vec![], false),
        (KeyUsagePurpose::KeyEncipherment, vec![client], false),
    ] {
        let mut params = CertificateParams::default();
        params.distinguished_name = rcgen::DistinguishedName::new();
        let names = &mut params.distinguished_name;
        names.push(DnType::CommonName, "kubelik-admin");
        names.push(DnType::OrganizationName, "system:masters");
        params.not_before = start() - Duration::days(1);
        params.not_after = start() + Duration::days(300);
        params.key_usages = vec![key_usage];
        params.extended_key_usages = usages;
        let certificate = params.signed_by(&key, &issuer).expect("sign").pem();
        fs::write(dir.path().join("admin.crt"), certificate).expect("write");
        fs::write(dir.path().join("admin.key"), key.serialize_pem()).expect("write");
        let expected: &[&str] = if is_kept { &[] } else { &["admin"] };
        assert_eq!(ensure_at(dir.path(), start()).issued, expected);
    }
}

#[test]
fn certificates_are_renewed_before_they_expire() {
    let dir = tempdir();
    let first = ensure_at(dir.path(), start());
    let later = start() + Duration::days(340);
    let second = ensure_at(dir.path(), later);
    assert_eq!(
        second.issued,
        ["apiserver", "admin", "node", "front-proxy-client"]
    );
    assert_eq!(second.ca_certificate, first.ca_certificate);
    assert_ne!(second.server.key, first.server.key);
    let server = details(&second.server.certificate, &second.ca_certificate);
    assert_eq!(server.not_after, later + Duration::days(365));
}

#[test]
fn certificates_never_outlive_the_authority() {
    let dir = tempdir();
    ensure_at(dir.path(), start());
    let late = start() + Duration::days(3640);
    let pki = ensure_at(dir.path(), late);
    let server = details(&pki.server.certificate, &pki.ca_certificate);
    assert_eq!(server.not_after, start() + Duration::days(3650));
    // Renewing again could not extend them.
    assert!(ensure_at(dir.path(), late).issued.is_empty());

    let error = ensure(
        dir.path(),
        "node-1",
        address(LOOPBACK),
        start() + Duration::days(3651),
    )
    .expect_err("expired authority");
    assert!(error.to_string().contains("expired on"), "{error}");
}

#[test]
fn changed_names_reissue_only_the_affected_certificates() {
    let dir = tempdir();
    ensure_at(dir.path(), start());
    let issued = |node: &str, bind: &str| {
        ensure(dir.path(), node, address(bind), start())
            .expect("ensure")
            .issued
    };
    assert_eq!(issued("node-1", "192.0.2.7"), ["apiserver"]);
    assert_eq!(issued("node-2", "192.0.2.7"), ["apiserver", "node"]);
    assert!(issued("node-2", "192.0.2.7").is_empty());
    assert_eq!(issued("node-2", "0.0.0.0"), ["apiserver"]);
}

#[test]
fn damaged_or_mismatched_certificates_are_reissued() {
    let dir = tempdir();
    ensure_at(dir.path(), start());
    let file = |name: &str| dir.path().join(name);
    // The state after a crash between writing the key and writing the certificate.
    fs::copy(file("node.key"), file("admin.key")).expect("copy key");
    fs::write(file("apiserver.crt"), "damaged").expect("write");
    fs::remove_file(file("node.crt")).expect("remove");
    assert_eq!(
        ensure_at(dir.path(), start()).issued,
        ["apiserver", "admin", "node"]
    );
    assert!(ensure_at(dir.path(), start()).issued.is_empty());
}

#[test]
fn certificates_of_another_authority_are_reissued() {
    let (dir, other) = (tempdir(), tempdir());
    ensure_at(dir.path(), start());
    ensure_at(other.path(), start());
    for name in ["admin.key", "admin.crt"] {
        fs::copy(other.path().join(name), dir.path().join(name)).expect("copy");
    }
    assert_eq!(ensure_at(dir.path(), start()).issued, ["admin"]);
}

#[test]
fn an_interrupted_authority_creation_continues_with_the_same_key() {
    let dir = tempdir();
    let first = ensure_at(dir.path(), start());
    fs::remove_file(dir.path().join("ca.crt")).expect("remove");
    let second = ensure_at(dir.path(), start());
    assert_eq!(second.issued, ["ca"]);
    assert_eq!(second.admin, first.admin);
    details(&second.admin.certificate, &second.ca_certificate);
}

#[test]
fn an_unusable_authority_is_reported_and_never_replaced() {
    let dir = tempdir();
    ensure_at(dir.path(), start());
    let (certificate, key) = (dir.path().join("ca.crt"), dir.path().join("ca.key"));
    let original = (
        fs::read(&certificate).expect("read"),
        fs::read(&key).expect("read"),
    );
    let fails = || {
        let before = fs::read(&certificate).expect("read");
        let error =
            ensure(dir.path(), "node-1", address(LOOPBACK), start()).expect_err("must fail");
        assert_eq!(fs::read(&certificate).expect("read"), before);
        error
    };

    fs::write(&certificate, "damaged").expect("write");
    assert!(matches!(fails(), PkiError::InvalidCa { .. }));
    fs::copy(dir.path().join("admin.crt"), &certificate).expect("copy");
    assert!(matches!(fails(), PkiError::InvalidCa { .. }));
    fs::write(&certificate, &original.0).expect("write");

    fs::copy(dir.path().join("admin.key"), &key).expect("copy");
    assert!(matches!(fails(), PkiError::InvalidCa { .. }));
    fs::remove_file(&key).expect("remove");
    assert!(matches!(fails(), PkiError::CaKeyMissing(_)));
    assert!(!key.exists());
}

#[test]
fn keys_readable_by_other_users_are_refused() {
    let dir = tempdir();
    ensure_at(dir.path(), start());
    for name in ["ca.key", "admin.key"] {
        let key = dir.path().join(name);
        fs::set_permissions(&key, fs::Permissions::from_mode(0o640)).expect("chmod");
        let error =
            ensure(dir.path(), "node-1", address(LOOPBACK), start()).expect_err("must fail");
        assert!(
            matches!(&error, PkiError::KeyPermissions { path, mode: 0o640 } if *path == key),
            "{error}"
        );
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).expect("chmod");
    }
}

#[test]
fn server_urls_are_reachable_from_this_machine() {
    for (bind, url) in [
        ("127.0.0.1", "https://127.0.0.1:6443"),
        ("192.0.2.7", "https://192.0.2.7:6443"),
        ("0.0.0.0", "https://127.0.0.1:6443"),
        ("::", "https://[::1]:6443"),
    ] {
        assert_eq!(kubeconfig::server_url(address(bind), 6443), url);
    }
}

#[test]
fn the_kubeconfig_is_private_and_rewritten_only_when_needed() {
    let dir = tempdir();
    let pki = ensure_at(&dir.path().join("pki"), start());
    let path = dir.path().join("admin.kubeconfig");
    let contents = kubeconfig::render("https://127.0.0.1:6443", &pki);
    let config: Value = serde_json::from_str(&contents).expect("JSON");
    assert_eq!(
        config["clusters"][0]["cluster"]["server"],
        "https://127.0.0.1:6443"
    );
    assert_eq!(config["current-context"], config["contexts"][0]["name"]);

    assert!(kubeconfig::write(&path, &contents).expect("write"));
    assert_eq!(mode(&path), 0o600);
    assert!(!kubeconfig::write(&path, &contents).expect("write"));

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
    assert!(kubeconfig::write(&path, &contents).expect("write"));
    assert_eq!(mode(&path), 0o600);
    let other = kubeconfig::render("https://127.0.0.1:7443", &pki);
    assert!(kubeconfig::write(&path, &other).expect("write"));
    assert_eq!(fs::read_to_string(&path).expect("read"), other);
}
