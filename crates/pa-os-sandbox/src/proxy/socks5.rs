//! The SOCKS5 side of the proxy (RFC 1928): no authentication, `CONNECT`
//! only (no `BIND`, no UDP), targets by name, IPv4 or IPv6.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, TcpStream};

use super::{OpenError, ProxyProtocol, Shared};

/// The protocol version byte, which is also how the listener tells a
/// SOCKS5 client from an HTTP one.
pub(super) const VERSION: u8 = 0x05;

const NO_AUTHENTICATION: u8 = 0x00;
const NO_ACCEPTABLE_METHOD: u8 = 0xff;
const CMD_CONNECT: u8 = 0x01;
const ATYP_IPV4: u8 = 0x01;
const ATYP_DOMAIN: u8 = 0x03;
const ATYP_IPV6: u8 = 0x04;

/// Reply codes.
pub(crate) const REPLY_SUCCEEDED: u8 = 0x00;
pub(crate) const REPLY_GENERAL_FAILURE: u8 = 0x01;
pub(crate) const REPLY_NOT_ALLOWED: u8 = 0x02;
pub(crate) const REPLY_HOST_UNREACHABLE: u8 = 0x04;
pub(crate) const REPLY_COMMAND_NOT_SUPPORTED: u8 = 0x07;
pub(crate) const REPLY_ADDRESS_NOT_SUPPORTED: u8 = 0x08;

fn reply(client: &mut TcpStream, code: u8) -> io::Result<()> {
    // The bound address is not meaningful to a CONNECT client: 0.0.0.0:0.
    client.write_all(&[VERSION, code, 0, ATYP_IPV4, 0, 0, 0, 0, 0, 0])?;
    client.flush()
}

fn read_byte(client: &mut TcpStream) -> io::Result<u8> {
    let mut byte = [0u8; 1];
    client.read_exact(&mut byte)?;
    Ok(byte[0])
}

/// Serve a SOCKS5 client whose version byte was already read: the
/// upstream to relay to, or `None` when the request was refused.
pub(super) fn handshake(client: &mut TcpStream, shared: &Shared) -> io::Result<Option<TcpStream>> {
    let method_count = usize::from(read_byte(client)?);
    let mut methods = vec![0u8; method_count];
    client.read_exact(&mut methods)?;
    if !methods.contains(&NO_AUTHENTICATION) {
        client.write_all(&[VERSION, NO_ACCEPTABLE_METHOD])?;
        return Ok(None);
    }
    client.write_all(&[VERSION, NO_AUTHENTICATION])?;
    let mut request = [0u8; 4];
    client.read_exact(&mut request)?;
    let [version, command, _reserved, address_type] = request;
    if version != VERSION {
        reply(client, REPLY_GENERAL_FAILURE)?;
        return Ok(None);
    }
    let host = match address_type {
        ATYP_IPV4 => {
            let mut octets = [0u8; 4];
            client.read_exact(&mut octets)?;
            Ipv4Addr::from(octets).to_string()
        }
        ATYP_IPV6 => {
            let mut octets = [0u8; 16];
            client.read_exact(&mut octets)?;
            Ipv6Addr::from(octets).to_string()
        }
        ATYP_DOMAIN => {
            let length = usize::from(read_byte(client)?);
            let mut name = vec![0u8; length];
            client.read_exact(&mut name)?;
            match String::from_utf8(name) {
                Ok(name) if !name.is_empty() => name,
                _ => {
                    reply(client, REPLY_ADDRESS_NOT_SUPPORTED)?;
                    return Ok(None);
                }
            }
        }
        _ => {
            reply(client, REPLY_ADDRESS_NOT_SUPPORTED)?;
            return Ok(None);
        }
    };
    let mut port = [0u8; 2];
    client.read_exact(&mut port)?;
    let port = u16::from_be_bytes(port);
    if command != CMD_CONNECT {
        reply(client, REPLY_COMMAND_NOT_SUPPORTED)?;
        return Ok(None);
    }
    match shared.open(&host, port, ProxyProtocol::Socks5) {
        Ok(upstream) => {
            reply(client, REPLY_SUCCEEDED)?;
            Ok(Some(upstream))
        }
        Err(OpenError::Blocked(_)) => {
            reply(client, REPLY_NOT_ALLOWED)?;
            Ok(None)
        }
        Err(OpenError::Unreachable(_)) => {
            reply(client, REPLY_HOST_UNREACHABLE)?;
            Ok(None)
        }
    }
}
