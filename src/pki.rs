//! Certificate authority and certificates of the cluster.
//!
//! [`ensure`] creates what is missing and reissues certificates that are about to expire or no
//! longer match the configuration. The server calls it regularly. It never replaces an existing certificate authority, because
//! that would invalidate every kubeconfig and certificate issued so far.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind};
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PublicKeyData,
};
use thiserror::Error;
use time::{Duration, OffsetDateTime};
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::GeneralName;
use x509_parser::pem::parse_x509_pem;

use crate::api::service::API_ADDRESS;
use crate::auth::tokens::new_key;
use crate::files::write_atomically;

const CA_NAME: &str = "kubelik-ca";
/// Another authority, which only servers in Pods trust that extend the API.
const FRONT_CA: &str = "front-proxy-ca";
/// The name that these servers accept.
pub(crate) const FRONT_CLIENT: &str = "front-proxy-client";
/// All certificates that can be issued again at any time.
const ISSUED: [&str; 4] = ["apiserver", "admin", "node", FRONT_CLIENT];
const CA_VALIDITY: Duration = Duration::days(3650);
const VALIDITY: Duration = Duration::days(365);
/// Certificates are reissued when less than this remains.
const RENEW_BEFORE: Duration = Duration::days(30);
/// Certificates start in the past, so that clients with a slightly slow clock accept them.
const CLOCK_SKEW: Duration = Duration::hours(1);

/// Errors produced while creating or loading certificates.
#[derive(Debug, Error)]
pub enum PkiError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path} can be accessed by other users (mode {mode:03o}); run: chmod 600 {path}")]
    KeyPermissions { path: PathBuf, mode: u32 },
    #[error("certificate authority key {0} is missing; restore it from a backup")]
    CaKeyMissing(PathBuf),
    #[error("certificate authority {path} is not usable: {reason}")]
    InvalidCa { path: PathBuf, reason: String },
    #[error("cannot create certificate {name}: {source}")]
    Issue {
        name: &'static str,
        #[source]
        source: rcgen::Error,
    },
}

/// A PEM certificate and its PEM private key.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub certificate: String,
    pub key: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("certificate", &self.certificate)
            .field("key", &"[hidden]")
            .finish()
    }
}

/// Certificates needed to start the control plane and the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pki {
    pub ca_certificate: String,
    /// Serves the API.
    pub server: Credentials,
    /// Client certificate with full access to the cluster.
    pub admin: Credentials,
    /// Client certificate of the agent on this node.
    pub node: Credentials,
    /// Proves to servers that extend the API that a request comes from this one.
    pub front: Front,
    /// When the certificate authority expires, which only the user can replace.
    pub authority_expires: OffsetDateTime,
    /// When the first of the other certificates expires.
    pub expires: OffsetDateTime,
    /// Names of the certificates that this call created or reissued.
    pub issued: Vec<&'static str>,
}

/// The identity of this server for other servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Front {
    pub ca_certificate: String,
    pub client: Credentials,
}

/// What a certificate has to contain.
struct Profile {
    name: &'static str,
    common_name: String,
    organization: Option<&'static str>,
    /// Host names and IP addresses in text form.
    hosts: BTreeSet<String>,
    usage: ExtendedKeyUsagePurpose,
}

/// Load the certificates in `directory`, creating or reissuing them as needed.
///
/// The caller must make sure that only one process does this at a time.
pub fn ensure(
    directory: &Path,
    node_name: &str,
    bind_address: IpAddr,
    now: OffsetDateTime,
) -> Result<Pki, PkiError> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(io_error(directory))?;

    let mut issued = Vec::new();
    let ca = Ca::ensure(directory, "ca", CA_NAME, now, &mut issued)?;

    let mut hosts: BTreeSet<String> = [
        "localhost",
        "127.0.0.1",
        "::1",
        "kubernetes",
        "kubernetes.default",
        "kubernetes.default.svc",
        "kubernetes.default.svc.cluster.local",
        node_name,
    ]
    .map(str::to_owned)
    .into();
    hosts.insert(API_ADDRESS.to_string());
    if !bind_address.is_unspecified() {
        hosts.insert(bind_address.to_string());
    }

    let mut ensure = |profile| ca.ensure_issued(directory, &profile, now, &mut issued);
    let server = ensure(Profile {
        name: "apiserver",
        common_name: "kube-apiserver".to_owned(),
        organization: None,
        hosts,
        usage: ExtendedKeyUsagePurpose::ServerAuth,
    })?;
    // Kubernetes grants full access to the group system:masters.
    let admin = ensure(Profile {
        name: "admin",
        common_name: "kubelik-admin".to_owned(),
        organization: Some("system:masters"),
        hosts: BTreeSet::new(),
        usage: ExtendedKeyUsagePurpose::ClientAuth,
    })?;
    let node = ensure(Profile {
        name: "node",
        common_name: format!("system:node:{node_name}"),
        organization: Some("system:nodes"),
        hosts: BTreeSet::new(),
        usage: ExtendedKeyUsagePurpose::ClientAuth,
    })?;

    let front = ensure_front(directory, now, &mut issued)?;

    let ends = [&server, &admin, &node, &front.client].map(|credentials| {
        let certificate = &credentials.certificate;
        with_certificate(certificate, |parsed| {
            parsed.validity().not_after.to_datetime()
        })
    });
    Ok(Pki {
        authority_expires: ca.not_after,
        expires: ends.into_iter().flatten().min().unwrap_or(ca.not_after),
        ca_certificate: ca.certificate,
        server,
        admin,
        node,
        front,
        issued,
    })
}

/// The authority for these certificates can be replaced, because the server tells the others about it.
fn ensure_front(
    directory: &Path,
    now: OffsetDateTime,
    issued: &mut Vec<&'static str>,
) -> Result<Front, PkiError> {
    let ends_soon = |ca: &Ca| ca.not_after < now + RENEW_BEFORE;
    let ca = match Ca::ensure(directory, FRONT_CA, FRONT_CA, now, issued) {
        Ok(ca) if !ends_soon(&ca) => ca,
        Err(error)
            if !matches!(
                error,
                PkiError::InvalidCa { .. } | PkiError::CaKeyMissing(_)
            ) =>
        {
            return Err(error);
        }
        _ => {
            remove(directory, FRONT_CA)?;
            Ca::ensure(directory, FRONT_CA, FRONT_CA, now, issued)?
        }
    };
    let profile = Profile {
        name: FRONT_CLIENT,
        common_name: FRONT_CLIENT.to_owned(),
        organization: None,
        hosts: BTreeSet::new(),
        usage: ExtendedKeyUsagePurpose::ClientAuth,
    };
    Ok(Front {
        client: ca.ensure_issued(directory, &profile, now, issued)?,
        ca_certificate: ca.certificate,
    })
}

/// Load the key that signs the tokens of ServiceAccounts, creating it if it is missing. Returns its
/// path and its PEM form.
pub fn token_key(directory: &Path) -> Result<(PathBuf, String), PkiError> {
    let path = directory.join("service-account.key");
    if let Some(key) = read_key(&path)? {
        return Ok((path, key));
    }
    let key = new_key().map_err(issue_error("service-account"))?;
    write(&path, &key, 0o600)?;
    Ok((path, key))
}

/// The certificates and keys in a directory.
pub(crate) fn files(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        // Others are leftovers of an interrupted change.
        let is_own = path
            .extension()
            .is_some_and(|extension| extension == "crt" || extension == "key");
        if is_own {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

/// When certificates end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Expiry {
    pub(crate) authority: OffsetDateTime,
    /// The first of the others.
    pub(crate) issued: OffsetDateTime,
}

/// Read when the certificates in a directory end, without changing anything. `None` if there are
/// none.
pub(crate) fn expiry(directory: &Path) -> Result<Option<Expiry>, PkiError> {
    let end = |name: &str| -> Result<Option<OffsetDateTime>, PkiError> {
        let (path, _) = paths(directory, name);
        let Some(certificate) = read(&path)? else {
            return Ok(None);
        };
        let end = with_certificate(&certificate, |parsed| {
            parsed.validity().not_after.to_datetime()
        });
        let unreadable = || invalid_ca(&path, "cannot read certificate".to_owned());
        end.ok_or_else(unreadable).map(Some)
    };
    let Some(authority) = end("ca")? else {
        return Ok(None);
    };
    let mut issued = authority;
    for name in ISSUED {
        issued = issued.min(end(name)?.unwrap_or(issued));
    }
    Ok(Some(Expiry { authority, issued }))
}

/// Check that a directory has a usable certificate authority. Everything else can be replaced.
pub(crate) fn check(directory: &Path, now: OffsetDateTime) -> Result<(), PkiError> {
    let (certificate_path, _) = paths(directory, "ca");
    if !certificate_path.exists() {
        return Err(invalid_ca(
            &certificate_path,
            "it does not exist".to_owned(),
        ));
    }
    Ca::ensure(directory, "ca", CA_NAME, now, &mut Vec::new()).map(drop)
}

/// Delete the certificates that [`ensure`] can issue again.
pub(crate) fn remove_issued(directory: &Path) -> Result<(), PkiError> {
    ISSUED
        .into_iter()
        .try_for_each(|name| remove(directory, name))
}

/// Delete a certificate and its key.
fn remove(directory: &Path, name: &str) -> Result<(), PkiError> {
    let (certificate, key) = paths(directory, name);
    for path in [certificate, key] {
        match fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                return Err(io_error(&path)(error));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Issues requested certificates with the certificate authority of the cluster. It reads the
/// authority for every certificate, so that it always uses the current one.
#[derive(Debug, Clone)]
pub struct Signer {
    directory: PathBuf,
}

/// What a requested certificate may be used for.
pub(crate) struct Grant {
    pub client: bool,
    pub server: bool,
    pub key_encipherment: bool,
    pub lifetime: Duration,
}

impl Signer {
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
        }
    }

    /// A PEM certificate for a PEM request.
    pub(crate) fn sign(
        &self,
        pem_request: &str,
        grant: &Grant,
        now: OffsetDateTime,
    ) -> Result<String, String> {
        let mut issued = Vec::new();
        let ca = Ca::load(&self.directory, now, &mut issued).map_err(|error| error.to_string())?;
        let mut request = rcgen::CertificateSigningRequestParams::from_pem(pem_request)
            .map_err(|error| format!("cannot read the request: {error}"))?;
        check_unique_attributes(
            request.params.distinguished_name.iter().count(),
            pem_request,
        )?;
        let params = &mut request.params;
        params.is_ca = rcgen::IsCa::ExplicitNoCa;
        params.not_before = now - CLOCK_SKEW;
        params.not_after = (now + grant.lifetime).min(ca.not_after);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        if grant.key_encipherment {
            params.key_usages.push(KeyUsagePurpose::KeyEncipherment);
        }
        params.extended_key_usages = Vec::new();
        if grant.client {
            params
                .extended_key_usages
                .push(ExtendedKeyUsagePurpose::ClientAuth);
        }
        if grant.server {
            params
                .extended_key_usages
                .push(ExtendedKeyUsagePurpose::ServerAuth);
        }
        params.use_authority_key_identifier_extension = true;
        let serial: [u8; 16] = rand_serial();
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
        let certificate = request
            .signed_by(&ca.issuer)
            .map_err(|error| format!("cannot sign: {error}"))?;
        Ok(certificate.pem())
    }
}

/// The certificate has one value for each type of attribute in its subject, so a request with
/// several, for example several organizations, would lose some of them.
fn check_unique_attributes(kept: usize, pem_request: &str) -> Result<(), String> {
    use x509_parser::prelude::FromDer;
    let (_, pem) = x509_parser::pem::parse_x509_pem(pem_request.as_bytes())
        .map_err(|error| format!("cannot read the request: {error}"))?;
    let (_, request) =
        x509_parser::certification_request::X509CertificationRequest::from_der(&pem.contents)
            .map_err(|error| format!("cannot read the request: {error}"))?;
    let count = request
        .certification_request_info
        .subject
        .iter_attributes()
        .count();
    if count != kept {
        return Err(
            "subjects with an attribute type more than once, such as several \
                    organizations, are not supported"
                .to_owned(),
        );
    }
    Ok(())
}

/// A positive random serial number, as RFC 5280 asks for.
fn rand_serial() -> [u8; 16] {
    let mut serial = *uuid::Uuid::new_v4().as_bytes();
    serial[0] &= 0x7f;
    serial
}

struct Ca {
    certificate: String,
    not_after: OffsetDateTime,
    issuer: Issuer<'static, KeyPair>,
}

impl Ca {
    /// The authority of the cluster, which must exist.
    fn load(
        directory: &Path,
        now: OffsetDateTime,
        issued: &mut Vec<&'static str>,
    ) -> Result<Self, PkiError> {
        let (certificate_path, key_path) = paths(directory, "ca");
        if read(&certificate_path)?.is_none() {
            return Err(invalid_ca(
                &certificate_path,
                "it does not exist".to_owned(),
            ));
        }
        if read_key(&key_path)?.is_none() {
            return Err(PkiError::CaKeyMissing(key_path));
        }
        Self::ensure(directory, "ca", CA_NAME, now, issued)
    }

    fn ensure(
        directory: &Path,
        name: &'static str,
        common_name: &str,
        now: OffsetDateTime,
        issued: &mut Vec<&'static str>,
    ) -> Result<Self, PkiError> {
        let (certificate_path, key_path) = paths(directory, name);
        let certificate = read(&certificate_path)?;
        let key = match (read_key(&key_path)?, &certificate) {
            (Some(pem), _) => KeyPair::from_pem(&pem)
                .map_err(|error| invalid_ca(&key_path, format!("cannot read key: {error}")))?,
            (None, Some(_)) => return Err(PkiError::CaKeyMissing(key_path)),
            (None, None) => {
                let key = KeyPair::generate().map_err(issue_error(name))?;
                write(&key_path, &key.serialize_pem(), 0o600)?;
                key
            }
        };
        let certificate = match certificate {
            Some(certificate) => certificate,
            // The key is written first. If only the key exists, creating the certificate was
            // interrupted. Repeating it with the same key keeps issued certificates valid.
            None => {
                let certificate = ca_params(common_name, now)
                    .self_signed(&key)
                    .map_err(issue_error(name))?
                    .pem();
                write(&certificate_path, &certificate, 0o644)?;
                issued.push(name);
                certificate
            }
        };

        let not_after = with_certificate(&certificate, |parsed| {
            if !parsed.is_ca() {
                return Err("it is not a certificate authority".to_owned());
            }
            if parsed.public_key().raw != key.subject_public_key_info() {
                return Err("certificate and key do not belong together".to_owned());
            }
            let not_after = parsed.validity().not_after.to_datetime();
            if not_after <= now {
                return Err(format!("it expired on {}", not_after.date()));
            }
            Ok(not_after)
        })
        .unwrap_or_else(|| Err("cannot read certificate".to_owned()))
        .map_err(|reason| invalid_ca(&certificate_path, reason))?;
        let issuer = Issuer::from_ca_cert_pem(&certificate, key)
            .map_err(|error| invalid_ca(&certificate_path, error.to_string()))?;

        Ok(Self {
            certificate,
            not_after,
            issuer,
        })
    }

    fn ensure_issued(
        &self,
        directory: &Path,
        profile: &Profile,
        now: OffsetDateTime,
        issued: &mut Vec<&'static str>,
    ) -> Result<Credentials, PkiError> {
        let (certificate_path, key_path) = paths(directory, profile.name);
        if let (Some(certificate), Some(key)) = (read(&certificate_path)?, read_key(&key_path)?) {
            let existing = Credentials { certificate, key };
            if self.is_current(&existing, profile, now) {
                return Ok(existing);
            }
        }

        let credentials = self
            .issue(profile, now)
            .map_err(issue_error(profile.name))?;
        // If this is interrupted, key and certificate do not match and are issued again.
        write(&key_path, &credentials.key, 0o600)?;
        write(&certificate_path, &credentials.certificate, 0o644)?;
        issued.push(profile.name);
        Ok(credentials)
    }

    fn issue(&self, profile: &Profile, now: OffsetDateTime) -> Result<Credentials, rcgen::Error> {
        let mut params = CertificateParams::new(Vec::from_iter(profile.hosts.iter().cloned()))?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, &*profile.common_name);
        if let Some(organization) = profile.organization {
            params
                .distinguished_name
                .push(DnType::OrganizationName, organization);
        }
        params.not_before = now - CLOCK_SKEW;
        params.not_after = (now + VALIDITY).min(self.not_after);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![profile.usage.clone()];
        params.use_authority_key_identifier_extension = true;

        let key = KeyPair::generate()?;
        Ok(Credentials {
            certificate: params.signed_by(&key, &self.issuer)?.pem(),
            key: key.serialize_pem(),
        })
    }

    /// Whether existing credentials can still be used for `profile`.
    fn is_current(
        &self,
        credentials: &Credentials,
        profile: &Profile,
        now: OffsetDateTime,
    ) -> bool {
        let Ok(key) = KeyPair::from_pem(&credentials.key) else {
            return false;
        };
        // Close to the end of the authority, a new certificate would not last longer either.
        let renew_at = (now + RENEW_BEFORE).min(self.not_after);
        with_certificate(&credentials.certificate, |certificate| {
            let validity = certificate.validity();
            certificate.public_key().raw == key.subject_public_key_info()
                && self.has_signed(certificate)
                && validity.not_before.to_datetime() <= now
                && validity.not_after.to_datetime() >= renew_at
                && common_name(certificate) == Some(&profile.common_name)
                && organization(certificate) == profile.organization
                && hosts(certificate) == profile.hosts
                && is_for(certificate, &profile.usage)
        })
        .unwrap_or(false)
    }

    fn has_signed(&self, certificate: &X509Certificate<'_>) -> bool {
        with_certificate(&self.certificate, |ca| {
            certificate.verify_signature(Some(ca.public_key())).is_ok()
        })
        .unwrap_or(false)
    }
}

fn ca_params(common_name: &str, now: OffsetDateTime) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, common_name);
    params.not_before = now - CLOCK_SKEW;
    params.not_after = now + CA_VALIDITY;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params
}

/// Parse a PEM certificate and pass it to `inspect`. Returns `None` if it cannot be parsed.
fn with_certificate<T>(pem: &str, inspect: impl FnOnce(&X509Certificate<'_>) -> T) -> Option<T> {
    let (_, pem) = parse_x509_pem(pem.as_bytes()).ok()?;
    let certificate = pem.parse_x509().ok()?;
    Some(inspect(&certificate))
}

fn common_name<'a>(certificate: &'a X509Certificate<'_>) -> Option<&'a str> {
    certificate
        .subject()
        .iter_common_name()
        .next()?
        .as_str()
        .ok()
}

fn organization<'a>(certificate: &'a X509Certificate<'_>) -> Option<&'a str> {
    let mut names = certificate.subject().iter_organization();
    names.next()?.as_str().ok()
}

/// Whether a certificate can be used for this, and nothing else.
fn is_for(certificate: &X509Certificate<'_>, usage: &ExtendedKeyUsagePurpose) -> bool {
    let key = certificate.key_usage().ok().flatten();
    let extended = certificate.extended_key_usage().ok().flatten();
    let (Some(key), Some(extended)) = (key, extended) else {
        return false;
    };
    let expected = match usage {
        ExtendedKeyUsagePurpose::ServerAuth => (true, false),
        ExtendedKeyUsagePurpose::ClientAuth => (false, true),
        _ => return false,
    };
    key.value.digital_signature()
        && !extended.value.any
        && (extended.value.server_auth, extended.value.client_auth) == expected
}

fn hosts(certificate: &X509Certificate<'_>) -> BTreeSet<String> {
    let Ok(Some(extension)) = certificate.subject_alternative_name() else {
        return BTreeSet::new();
    };
    extension
        .value
        .general_names
        .iter()
        .map(|name| match name {
            GeneralName::DNSName(name) => (*name).to_owned(),
            GeneralName::IPAddress(bytes) => match **bytes {
                [a, b, c, d] => IpAddr::from([a, b, c, d]).to_string(),
                _ => <[u8; 16]>::try_from(*bytes)
                    .map(|bytes| IpAddr::from(bytes).to_string())
                    .unwrap_or_default(),
            },
            other => other.to_string(),
        })
        .collect()
}

fn paths(directory: &Path, name: &str) -> (PathBuf, PathBuf) {
    (
        directory.join(format!("{name}.crt")),
        directory.join(format!("{name}.key")),
    )
}

fn read(path: &Path) -> Result<Option<String>, PkiError> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(path)(error)),
    }
}

/// Read a private key, refusing it if other users could have read it as well.
fn read_key(path: &Path) -> Result<Option<String>, PkiError> {
    let Some(contents) = read(path)? else {
        return Ok(None);
    };
    let mode = fs::metadata(path)
        .map_err(io_error(path))?
        .permissions()
        .mode()
        & 0o777;
    if mode & 0o077 != 0 {
        return Err(PkiError::KeyPermissions {
            path: path.to_path_buf(),
            mode,
        });
    }
    Ok(Some(contents))
}

fn write(path: &Path, contents: &str, mode: u32) -> Result<(), PkiError> {
    write_atomically(path, contents.as_bytes(), mode).map_err(io_error(path))
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> PkiError {
    let path = path.to_path_buf();
    move |source| PkiError::Io { path, source }
}

fn issue_error(name: &'static str) -> impl FnOnce(rcgen::Error) -> PkiError {
    move |source| PkiError::Issue { name, source }
}

fn invalid_ca(path: &Path, reason: String) -> PkiError {
    PkiError::InvalidCa {
        path: path.to_path_buf(),
        reason,
    }
}
