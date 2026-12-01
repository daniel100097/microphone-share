use std::{
    io,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use socket2::{Domain, Protocol, Socket, Type};

pub const DEFAULT_PORT: u16 = 47321;

// A dual-stack listener reports IPv4 callers as mapped IPv6 addresses.
// Retain the interface scope of native link-local IPv6 addresses.
pub fn peer_address(stream: &TcpStream) -> io::Result<SocketAddr> {
    let addr = stream.peer_addr()?;
    Ok(match addr {
        SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_some() => {
            SocketAddr::new(addr.ip().to_canonical(), addr.port())
        }
        _ => addr,
    })
}

pub fn listen(port: u16) -> io::Result<TcpListener> {
    let bind = |addr: SocketAddr| {
        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        if addr.is_ipv6() {
            socket.set_only_v6(false)?;
        }
        socket.set_reuse_address(true)?;
        socket.bind(&addr.into())?;
        socket.listen(16)?;
        Ok(TcpListener::from(socket))
    };
    bind(([0; 8], port).into()).or_else(|_: io::Error| bind(([0; 4], port).into()))
}

/// Return a complete address for DNS or numeric resolution on the dialing worker.
pub fn endpoint(text: &str) -> Result<String> {
    let text = text.trim();
    ensure!(!text.is_empty(), "Enter a hostname or IP address.");
    ensure!(
        text.len() <= 300 && !text.chars().any(|c| c.is_whitespace() || c.is_control()),
        "The address contains invalid characters."
    );
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT).to_string());
    }
    if let Ok(addr) = text.parse::<SocketAddr>() {
        ensure!(addr.port() != 0, "Enter a port between 1 and 65535.");
        return Ok(addr.to_string());
    }
    if let Some(ip) = text.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let ip = ip
            .parse::<std::net::Ipv6Addr>()
            .context("Invalid IPv6 address")?;
        return Ok(format!("[{ip}]:{DEFAULT_PORT}"));
    }
    let (host, port) = match text.split_once(':') {
        Some((host, port)) => (
            host,
            port.parse::<u16>()
                .context("Enter a port between 1 and 65535. Use [IPv6]:port for IPv6.")?,
        ),
        None => (text, DEFAULT_PORT),
    };
    ensure!(
        !host.is_empty() && !host.contains(['/', '[', ']']),
        "Enter a hostname or IP address."
    );
    ensure!(port != 0, "Enter a port between 1 and 65535.");
    Ok(format!("{host}:{port}"))
}

pub enum Target {
    Address(String),
    Nearby(Vec<SocketAddr>),
}

impl Target {
    pub fn connect(self) -> Result<TcpStream> {
        let addresses = match self {
            Self::Address(addr) => addr
                .to_socket_addrs()
                .with_context(|| format!("Resolving {addr}"))?
                .collect(),
            Self::Nearby(addresses) => addresses,
        };
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut last = None;
        for addr in addresses {
            let time = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(4));
            if time.is_zero() {
                break;
            }
            match TcpStream::connect_timeout(&addr, time) {
                Ok(stream) => return Ok(stream),
                Err(error) => last = Some((addr, error)),
            }
        }
        if let Some((addr, error)) = last {
            return Err(error).with_context(|| format!("Could not connect to {addr}"));
        }
        bail!("No reachable address was found for this device.")
    }
}

pub fn accept_connections(
    listener: TcpListener,
    deliver: impl Fn(TcpStream) -> bool + Send + 'static,
) {
    thread::spawn(move || {
        for incoming in listener.incoming() {
            match incoming {
                Ok(socket) => {
                    if !deliver(socket) {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => thread::sleep(Duration::from_millis(250)),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn direct_addresses() {
        for (text, expected) in [
            (" studio.local ", "studio.local:47321"),
            ("192.0.2.1:8000", "192.0.2.1:8000"),
            ("::1", "[::1]:47321"),
            ("[::1]", "[::1]:47321"),
            ("[::1]:8000", "[::1]:8000"),
        ] {
            assert_eq!(endpoint(text).unwrap(), expected);
        }
        for text in [
            "",
            ":8000",
            "host:0",
            "[::1]:65536",
            "host:",
            "host:abc",
            "tcp://host",
            "a b",
        ] {
            assert!(endpoint(text).is_err(), "{text}");
        }
    }
}
