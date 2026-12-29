//! Requests to the network code of the kernel, for which there is no suitable program.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::OwnedFd;

use rustix::io::Errno;
use rustix::net::netlink::{NETFILTER, SocketAddrNetlink};
use rustix::net::{
    AddressFamily, Protocol, RecvFlags, SendFlags, SocketFlags, SocketType, recv, sendto,
    socket_with,
};

const HEADER: usize = 16;
// Types of messages.
const ERROR: u16 = 2;
const DONE: u16 = 3;
const NEW_ADDRESS: u16 = 20;
const GET_CONNECTION: u16 = 1 << 8 | 1;
const DELETE_CONNECTION: u16 = 1 << 8 | 2;
// Flags of requests.
const REQUEST: u16 = 0x1;
const ACKNOWLEDGE: u16 = 0x4;
const DUMP: u16 = 0x300;
const CREATE: u16 = 0x400;
const EXCLUSIVE: u16 = 0x200;

const INET: u8 = 2;
/// The address is only valid on this host.
const SCOPE_HOST: u8 = 254;
/// The interface `lo` always has this number.
const LOOPBACK: u32 = 1;
const UDP: u8 = 17;

// Attributes of connections. Some have others inside.
const ORIGINAL: u16 = 1;
const REPLY: u16 = 2;
const ID: u16 = 12;
const ADDRESSES: u16 = 1;
const PORTS: u16 = 2;

/// Give the loopback interface an address, which also makes its whole network local.
pub(super) fn add_loopback_address(address: Ipv4Addr, prefix: u8) -> io::Result<()> {
    let mut body = vec![INET, prefix, 0, SCOPE_HOST];
    body.extend(LOOPBACK.to_ne_bytes());
    for kind in [1, 2] {
        push_attribute(&mut body, kind, &address.octets());
    }
    // Addresses and routes have the protocol with the number zero.
    let mut socket = Socket::open(None)?;
    match socket.change(NEW_ADDRESS, CREATE | EXCLUSIVE, &body) {
        Err(error) if error.raw_os_error() == Some(Errno::EXIST.raw_os_error()) => Ok(()),
        result => result,
    }
}

/// A UDP flow that the kernel remembers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Flow {
    /// Where the client sends its packets.
    pub(super) target: SocketAddrV4,
    /// Who answers. This differs from the target if the address is translated.
    pub(super) server: SocketAddrV4,
}

/// Forget UDP flows, so that the next packet follows the present rules. Returns their number.
pub(super) fn forget_flows(is_stale: impl Fn(&Flow) -> bool) -> io::Result<usize> {
    let mut socket = Socket::open(Some(NETFILTER))?;
    let body = [INET, 0, 0, 0];
    let mut stale = Vec::new();
    socket.request(GET_CONNECTION, DUMP, &body, |entry| {
        if let Some((flow, identity)) = entry.get(4..).and_then(parse_flow)
            && is_stale(&flow)
        {
            stale.push(identity);
        }
    })?;
    for identity in &stale {
        let body = [&body[..], identity].concat();
        match socket.change(DELETE_CONNECTION, 0, &body) {
            // It ended in the meantime.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    Ok(stale.len())
}

/// Read an entry of the connection table. Also returns the attributes that identify it. `None` for
/// other protocols than UDP.
fn parse_flow(entry: &[u8]) -> Option<(Flow, Vec<u8>)> {
    let original = attribute(entry, ORIGINAL)?;
    let reply = attribute(entry, REPLY)?;
    let mut identity = Vec::new();
    push_attribute(&mut identity, ORIGINAL | NESTED, original);
    if let Some(id) = attribute(entry, ID) {
        push_attribute(&mut identity, ID, id);
    }
    let flow = Flow {
        // The attributes 1 and 2 of addresses, and 2 and 3 of ports, are the source and the target.
        target: endpoint(original, 2, 3)?,
        server: endpoint(reply, 1, 2)?,
    };
    Some((flow, identity))
}

fn endpoint(tuple: &[u8], address: u16, port: u16) -> Option<SocketAddrV4> {
    let ports = attribute(tuple, PORTS)?;
    if attribute(ports, 1)? != [UDP] {
        return None;
    }
    let address: [u8; 4] = attribute(attribute(tuple, ADDRESSES)?, address)?
        .try_into()
        .ok()?;
    let port = attribute(ports, port)?.try_into().ok()?;
    Some(SocketAddrV4::new(address.into(), u16::from_be_bytes(port)))
}

const NESTED: u16 = 0x8000;
/// The other bits of the type are flags.
const KIND: u16 = 0x3fff;

fn push_attribute(message: &mut Vec<u8>, kind: u16, value: &[u8]) {
    let length = u16::try_from(value.len() + 4).unwrap_or(u16::MAX);
    message.extend(length.to_ne_bytes());
    message.extend(kind.to_ne_bytes());
    message.extend(value);
    message.resize(message.len().next_multiple_of(4), 0);
}

/// Find an attribute by its type.
fn attribute(mut attributes: &[u8], kind: u16) -> Option<&[u8]> {
    loop {
        let length = usize::from(u16::from_ne_bytes(attributes.get(..2)?.try_into().ok()?));
        let found = u16::from_ne_bytes(attributes.get(2..4)?.try_into().ok()?);
        let value = attributes.get(4..length)?;
        if found & KIND == kind {
            return Some(value);
        }
        attributes = attributes.get(length.next_multiple_of(4)..)?;
    }
}

struct Socket {
    socket: OwnedFd,
    buffer: Vec<u8>,
}

impl Socket {
    fn open(protocol: Option<Protocol>) -> io::Result<Self> {
        let flags = SocketFlags::CLOEXEC;
        let family = AddressFamily::NETLINK;
        Ok(Self {
            socket: socket_with(family, SocketType::RAW, flags, protocol)?,
            // The kernel never sends more at once.
            buffer: vec![0; 64 * 1024],
        })
    }

    fn change(&mut self, kind: u16, flags: u16, body: &[u8]) -> io::Result<()> {
        self.request(kind, flags | ACKNOWLEDGE, body, |_| {})
    }

    /// Send a request, and pass on the contents of the answers until the last one.
    fn request(
        &mut self,
        kind: u16,
        flags: u16,
        body: &[u8],
        mut receive: impl FnMut(&[u8]),
    ) -> io::Result<()> {
        let length = u32::try_from(HEADER + body.len()).map_err(io::Error::other)?;
        let mut message = Vec::new();
        message.extend(length.to_ne_bytes());
        message.extend(kind.to_ne_bytes());
        message.extend((flags | REQUEST).to_ne_bytes());
        // The sequence number and the sender. One request at a time needs neither.
        message.extend([0; 8]);
        message.extend(body);
        let kernel = SocketAddrNetlink::new(0, 0);
        sendto(&self.socket, &message, SendFlags::empty(), &kernel)?;
        loop {
            let (count, _) = recv(&self.socket, &mut self.buffer[..], RecvFlags::empty())?;
            let mut messages = &self.buffer[..count];
            while let Some((header, _)) = messages.split_at_checked(HEADER) {
                let number = |range: std::ops::Range<usize>| {
                    let bytes = header[range].try_into().unwrap_or_default();
                    u32::from_ne_bytes(bytes) as usize
                };
                let length = number(0..4);
                let body = messages.get(HEADER..length);
                let body = body.ok_or(io::ErrorKind::InvalidData)?;
                match u16::from_ne_bytes([header[4], header[5]]) {
                    kind @ (ERROR | DONE) => {
                        // Zero is an acknowledgement.
                        let code = body
                            .first_chunk()
                            .map_or(0, |code| i32::from_ne_bytes(*code));
                        return match code {
                            0 => Ok(()),
                            code if kind == ERROR || code < 0 => {
                                Err(io::Error::from_raw_os_error(-code))
                            }
                            _ => Ok(()),
                        };
                    }
                    _ => receive(body),
                }
                let next = length.next_multiple_of(4).min(messages.len());
                messages = &messages[next..];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuple(source: SocketAddrV4, target: SocketAddrV4, protocol: u8) -> Vec<u8> {
        let mut addresses = Vec::new();
        push_attribute(&mut addresses, 1, &source.ip().octets());
        push_attribute(&mut addresses, 2, &target.ip().octets());
        let mut ports = Vec::new();
        push_attribute(&mut ports, 1, &[protocol]);
        push_attribute(&mut ports, 2, &source.port().to_be_bytes());
        push_attribute(&mut ports, 3, &target.port().to_be_bytes());
        let mut tuple = Vec::new();
        push_attribute(&mut tuple, ADDRESSES | NESTED, &addresses);
        push_attribute(&mut tuple, PORTS | NESTED, &ports);
        tuple
    }

    #[test]
    fn flows_are_read() {
        let address = |text: &str| text.parse::<SocketAddrV4>().expect("address");
        let (client, service) = (address("10.42.0.2:4000"), address("10.43.0.10:53"));
        let server = address("10.42.0.3:5353");
        let entry = |protocol| {
            let mut entry = Vec::new();
            let original = tuple(client, service, protocol);
            push_attribute(&mut entry, ORIGINAL | NESTED, &original);
            let reply = tuple(server, client, protocol);
            push_attribute(&mut entry, REPLY | NESTED, &reply);
            push_attribute(&mut entry, ID, &[1, 2, 3, 4]);
            entry
        };
        let (flow, identity) = parse_flow(&entry(UDP)).expect("a flow");
        let expected = Flow {
            target: service,
            server,
        };
        assert_eq!(flow, expected);
        assert_eq!(attribute(&identity, ID), Some(&[1, 2, 3, 4][..]));
        assert_eq!(
            attribute(&identity, ORIGINAL),
            Some(&tuple(client, service, UDP)[..])
        );
        assert_eq!(parse_flow(&entry(6)), None);
        assert_eq!(parse_flow(&entry(UDP)[..20]), None);
        assert_eq!(attribute(&[0, 0, 0, 0], 1), None);
    }
}
