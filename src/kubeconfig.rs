//! Kubeconfig file for the cluster administrator.

use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

use crate::files::write_atomically;
use crate::pki::Pki;

/// URL at which this machine reaches an API server with the given listener.
pub fn server_url(bind_address: IpAddr, port: u16) -> String {
    let address = match bind_address {
        IpAddr::V4(address) if address.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(address) if address.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        address => address,
    };
    format!("https://{}", SocketAddr::new(address, port))
}

/// Render a kubeconfig with administrator credentials. It is JSON, which is also valid YAML.
pub fn render(server_url: &str, pki: &Pki) -> String {
    let config = json!({
        "apiVersion": "v1",
        "kind": "Config",
        "clusters": [{
            "name": "konex",
            "cluster": {
                "server": server_url,
                "certificate-authority-data": STANDARD.encode(&pki.ca_certificate),
            },
        }],
        "users": [{
            "name": "konex-admin",
            "user": {
                "client-certificate-data": STANDARD.encode(&pki.admin.certificate),
                "client-key-data": STANDARD.encode(&pki.admin.key),
            },
        }],
        "contexts": [{
            "name": "konex",
            "context": {"cluster": "konex", "user": "konex-admin"},
        }],
        "current-context": "konex",
    });
    format!("{config:#}\n")
}

/// Write the kubeconfig, readable only by its owner. Returns whether the file changed.
pub fn write(path: &Path, contents: &str) -> io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;

    if fs::read_to_string(path).is_ok_and(|current| current == contents)
        && fs::metadata(path)?.permissions().mode() & 0o077 == 0
    {
        return Ok(false);
    }
    write_atomically(path, contents.as_bytes(), 0o600)?;
    Ok(true)
}
