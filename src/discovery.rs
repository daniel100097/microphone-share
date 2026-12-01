use std::collections::HashMap;
use std::fs;
use std::net::{SocketAddr, SocketAddrV6, UdpSocket};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use mdns_sd::{ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};

const SERVICE: &str = "_mic-share._tcp.local.";

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Peer {
    pub name: String,
    pub addresses: Vec<SocketAddr>,
}

pub fn local_name() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .and_then(|name| display_name(name.trim()))
        .unwrap_or_else(|| "Linux computer".into())
}

pub(crate) fn display_name(name: &str) -> Option<String> {
    let name: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || " .-_".contains(*c))
        .take(63)
        .collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Ask the kernel which local address it would use for multicast. UDP connect
/// only selects a route; no datagram is sent.
pub fn lan_address(port: u16) -> Option<SocketAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("224.0.0.251:5353").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    Some(SocketAddr::new(ip, port))
}

pub struct Discovery {
    daemon: ServiceDaemon,
    fullname: String,
}

fn endpoint(ip: &ScopedIp, port: u16) -> Option<SocketAddr> {
    let addr = ip.to_ip_addr();
    if addr.is_unspecified() || addr.is_multicast() || addr.is_loopback() {
        return None;
    }
    if let ScopedIp::V6(v6) = ip
        && v6.addr().is_unicast_link_local()
    {
        let scope = v6.scope_id().index;
        return (scope != 0).then(|| SocketAddr::V6(SocketAddrV6::new(*v6.addr(), port, 0, scope)));
    }
    Some(SocketAddr::new(addr, port))
}

impl Peer {
    fn from_service(info: &ResolvedService) -> Option<Self> {
        let name = display_name(info.get_property_val_str("name")?)?;
        let mut addresses: Vec<_> = info
            .get_addresses()
            .iter()
            .filter_map(|ip| endpoint(ip, info.port))
            .collect();
        addresses.sort_unstable();
        addresses.dedup();
        (info.port != 0 && !addresses.is_empty()).then_some(Self { name, addresses })
    }
}

impl Discovery {
    pub fn start(port: u16, publish: impl Fn(Vec<Peer>) + Send + 'static) -> Result<Self> {
        // Unique per launch, even for two computers with the same hostname.
        let uuid = fs::read_to_string("/proc/sys/kernel/random/uuid")
            .context("generate the discovery instance ID")?;
        let instance = format!("mic-{}", uuid.trim());
        let name = local_name();
        let info = ServiceInfo::new(
            SERVICE,
            &instance,
            &format!("{instance}.local."),
            "",
            port,
            &[("name", name.as_str())][..],
        )?
        .enable_addr_auto();
        let discovery = Self {
            daemon: ServiceDaemon::new()?,
            fullname: info.get_fullname().to_owned(),
        };
        let events = discovery.daemon.browse(SERVICE)?;
        discovery.daemon.register(info)?;
        let own = discovery.fullname.clone();
        thread::Builder::new()
            .name("mic-discovery".into())
            .spawn(move || {
                let mut peers = HashMap::new();
                while let Ok(event) = events.recv() {
                    let (id, updated) = match event {
                        ServiceEvent::ServiceResolved(info)
                            if !own.eq_ignore_ascii_case(&info.fullname) =>
                        {
                            (
                                info.fullname.to_ascii_lowercase(),
                                Peer::from_service(&info),
                            )
                        }
                        ServiceEvent::ServiceRemoved(_, id) => (id.to_ascii_lowercase(), None),
                        _ => continue,
                    };
                    if peers.get(&id) == updated.as_ref() {
                        continue;
                    }
                    match updated {
                        Some(peer) => peers.insert(id, peer),
                        None => peers.remove(&id),
                    };
                    let mut visible: Vec<_> = peers.values().cloned().collect();
                    visible.sort_unstable();
                    publish(visible);
                }
            })?;
        Ok(discovery)
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        if let Ok(done) = self.daemon.unregister(&self.fullname) {
            let _ = done.recv_timeout(Duration::from_millis(300));
        }
        let _ = self.daemon.shutdown();
    }
}
