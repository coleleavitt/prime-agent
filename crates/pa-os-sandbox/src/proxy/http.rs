//! The HTTP side of the proxy: `CONNECT host:port` tunnels and
//! absolute-form `http://` requests. Anything else gets `400`.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::TcpStream;

use super::{OpenError, ProxyProtocol, Shared};

/// The longest request head the proxy reads.
const MAX_HEAD: usize = 64 * 1024;

/// A parsed request head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestHead {
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) version: String,
    /// Header lines, without their line ends.
    pub(crate) headers: Vec<String>,
}

/// Where a request goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Destination {
    /// `CONNECT host:port`.
    Tunnel { host: String, port: u16 },
    /// `GET http://host[:port]/path`: forwarded with `path` as the target.
    Forward {
        host: String,
        port: u16,
        path: String,
    },
}

/// Split `host[:port]` (an IPv6 literal in brackets), with `default_port`
/// when none is given.
pub(crate) fn split_authority(authority: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        match after.strip_prefix(':') {
            Some(port) => (host, Some(port)),
            None if after.is_empty() => (host, None),
            None => return None,
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() || host.contains(['/', '@', ' ']) {
        return None;
    }
    let port = match port {
        Some(port) => port.parse::<u16>().ok().filter(|port| *port != 0)?,
        None => default_port?,
    };
    Some((host.to_string(), port))
}

impl RequestHead {
    /// Parse the head (everything before the blank line).
    pub(crate) fn parse(head: &str) -> Option<Self> {
        let mut lines = head.split("\r\n");
        let mut request_line = lines.next()?.split(' ');
        let method = request_line.next()?.to_string();
        let target = request_line.next()?.to_string();
        let version = request_line.next()?.to_string();
        if request_line.next().is_some() || !version.starts_with("HTTP/1.") {
            return None;
        }
        let headers = lines
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        Some(Self {
            method,
            target,
            version,
            headers,
        })
    }

    /// Where it goes, or `None` for a request a proxy does not serve
    /// (origin-form, `https://` without `CONNECT`, another scheme).
    pub(crate) fn destination(&self) -> Option<Destination> {
        if self.method.eq_ignore_ascii_case("CONNECT") {
            let (host, port) = split_authority(&self.target, None)?;
            return Some(Destination::Tunnel { host, port });
        }
        let scheme_end = self.target.find("://")?;
        if !self.target[..scheme_end].eq_ignore_ascii_case("http") {
            return None;
        }
        let rest = &self.target[scheme_end + 3..];
        let (authority, remainder) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let path = if remainder.starts_with('/') {
            remainder.to_string()
        } else {
            format!("/{remainder}")
        };
        let (host, port) = split_authority(authority, Some(80))?;
        Some(Destination::Forward { host, port, path })
    }

    /// The head sent upstream for a forwarded request: origin-form target,
    /// the proxy's own headers dropped, one request per connection.
    pub(crate) fn forwarded(&self, path: &str, host: &str, port: u16) -> String {
        let mut head = format!("{} {path} {}\r\n", self.method, self.version);
        let mut has_host = false;
        for header in &self.headers {
            let name = header
                .split_once(':')
                .map_or(header.as_str(), |(name, _)| name)
                .trim()
                .to_ascii_lowercase();
            match name.as_str() {
                "proxy-connection" | "proxy-authorization" | "connection" | "keep-alive" => {}
                _ => {
                    has_host |= name == "host";
                    head.push_str(header);
                    head.push_str("\r\n");
                }
            }
        }
        if !has_host {
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.to_string()
            };
            // Writing into a String cannot fail.
            let _ = if port == 80 {
                write!(head, "Host: {host}\r\n")
            } else {
                write!(head, "Host: {host}:{port}\r\n")
            };
        }
        head.push_str("Connection: close\r\n\r\n");
        head
    }
}

/// Read the request head that starts with `first`: the head and whatever
/// followed it in the same reads.
fn read_head(client: &mut TcpStream, first: u8) -> io::Result<Option<(String, Vec<u8>)>> {
    let mut buffer = vec![first];
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = buffer.split_off(end + 4);
            buffer.truncate(end);
            return Ok(String::from_utf8(buffer).ok().map(|head| (head, rest)));
        }
        if buffer.len() > MAX_HEAD {
            return Ok(None);
        }
        let read = client.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Write a short plain-text response and close.
fn respond(
    client: &mut TcpStream,
    status: &str,
    error: Option<&str>,
    body: &str,
) -> io::Result<()> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n",
        body.len() + 1
    );
    if let Some(error) = error {
        let _ = write!(response, "x-proxy-error: {error}\r\n");
    }
    response.push_str("\r\n");
    response.push_str(body);
    response.push('\n');
    client.write_all(response.as_bytes())?;
    client.flush()
}

/// Serve the HTTP request that starts with `first`: the upstream to relay
/// to (and the bytes to send it first), or `None` when the request was
/// answered here.
pub(super) fn handshake(
    client: &mut TcpStream,
    first: u8,
    shared: &Shared,
) -> io::Result<(Option<TcpStream>, Vec<u8>)> {
    let Some((head, rest)) = read_head(client, first)? else {
        respond(client, "400 Bad Request", None, "malformed request head")?;
        return Ok((None, Vec::new()));
    };
    let Some(request) = RequestHead::parse(&head) else {
        respond(client, "400 Bad Request", None, "malformed request line")?;
        return Ok((None, Vec::new()));
    };
    let Some(destination) = request.destination() else {
        respond(
            client,
            "400 Bad Request",
            None,
            "prime-agent sandbox proxy: send `CONNECT host:port` or an absolute `http://` URL",
        )?;
        return Ok((None, Vec::new()));
    };
    let (host, port, protocol) = match &destination {
        Destination::Tunnel { host, port } => (host, *port, ProxyProtocol::HttpConnect),
        Destination::Forward { host, port, .. } => (host, *port, ProxyProtocol::Http),
    };
    let upstream = match shared.open(host, port, protocol) {
        Ok(upstream) => upstream,
        Err(OpenError::Blocked(blocked)) => {
            respond(
                client,
                "403 Forbidden",
                Some(blocked.code()),
                &blocked.message(host),
            )?;
            return Ok((None, Vec::new()));
        }
        Err(OpenError::Unreachable(error)) => {
            respond(
                client,
                "502 Bad Gateway",
                None,
                &format!("cannot reach {host}:{port}: {error}"),
            )?;
            return Ok((None, Vec::new()));
        }
    };
    match destination {
        Destination::Tunnel { .. } => {
            client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
            Ok((Some(upstream), rest))
        }
        Destination::Forward { host, port, path } => {
            let mut first_bytes = request.forwarded(&path, &host, port).into_bytes();
            first_bytes.extend_from_slice(&rest);
            Ok((Some(upstream), first_bytes))
        }
    }
}
