//! Readiness notifications for systemd services with `Type=notify`.

use std::env;
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};

use tracing::warn;

/// Send a state such as `READY=1`. Does nothing when the service manager does not ask for it.
pub(super) fn send(state: &str) {
    if let Some(path) = env::var_os("NOTIFY_SOCKET")
        && let Err(error) = send_to(path.as_bytes(), state)
    {
        warn!("cannot notify the service manager: {error}");
    }
}

fn send_to(path: &[u8], state: &str) -> io::Result<()> {
    let address = match path {
        // A leading @ marks a socket in the abstract namespace.
        [b'@', name @ ..] => SocketAddr::from_abstract_name(name)?,
        path => SocketAddr::from_pathname(std::ffi::OsStr::from_bytes(path))?,
    };
    UnixDatagram::unbound()?.send_to_addr(state.as_bytes(), &address)?;
    Ok(())
}
