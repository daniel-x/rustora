// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Port forwarding through a UPnP router (`OpenRA.Game/Network/Nat.cs`), off unless `DiscoverNatDevices` is set.
//! NAT-PMP devices, which the C# Mono.Nat library also supports, are not handled.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Duration;
use web_time::Instant;

use igd_next::{Gateway, PortMappingProtocol, SearchOptions, search_gateway};

const DESCRIPTION: &str = "OpenRA";
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
/// The time after which the mapping is added again, which renews its lease. A rustora addition: OpenRA maps the port
/// once per Server object, so a server that waits longer than the lifetime for players is no longer reachable.
const RENEW_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// A forwarded port that is removed again with [`PortForward::remove`].
pub struct PortForward {
    gateway: Gateway,
    protocols: Vec<PortMappingProtocol>,
    port: u16,
    local: SocketAddr,
    lifetime: u32,
    renewed: Instant,
}

/// The local address of the route to `gateway`.
fn local_ip_towards(gateway: SocketAddr) -> std::io::Result<IpAddr> {
    let socket = UdpSocket::bind(("0.0.0.0", 0))?;
    socket.connect(gateway)?;
    Ok(socket.local_addr()?.ip())
}

impl PortForward {
    /// `TryForwardPort`: maps the external TCP `port` to this host for `lifetime` seconds, and with `udp` the UDP port
    /// of WebTransport too, a rustora addition. A failed UDP mapping only leaves WebTransport unreachable.
    pub fn try_forward(port: u16, lifetime: u32, udp: bool) -> Result<PortForward, String> {
        let mut options = SearchOptions::default();
        options.timeout = Some(SEARCH_TIMEOUT);
        let gateway = search_gateway(options).map_err(|e| e.to_string())?;
        let ip = local_ip_towards(gateway.addr).map_err(|e| e.to_string())?;
        let local = SocketAddr::new(ip, port);
        gateway
            .add_port(PortMappingProtocol::TCP, port, local, lifetime, DESCRIPTION)
            .map_err(|e| e.to_string())?;
        let mut protocols = vec![PortMappingProtocol::TCP];
        if udp {
            match gateway.add_port(PortMappingProtocol::UDP, port, local, lifetime, DESCRIPTION) {
                Ok(()) => protocols.push(PortMappingProtocol::UDP),
                Err(e) => log::info!(target: "nat", "UDP port forwarding failed: {e}"),
            }
        }
        Ok(PortForward {
            gateway,
            protocols,
            port,
            local,
            lifetime,
            renewed: Instant::now(),
        })
    }

    /// Adds the mapping again on a thread once `RENEW_INTERVAL` has passed since the last time.
    pub fn renew_if_due(&mut self) {
        if self.renewed.elapsed() < RENEW_INTERVAL {
            return;
        }
        self.renewed = Instant::now();
        let (gateway, port, local, lifetime) = (self.gateway.clone(), self.port, self.local, self.lifetime);
        let protocols = self.protocols.clone();
        std::thread::spawn(move || {
            for protocol in protocols {
                match gateway.add_port(protocol, port, local, lifetime, DESCRIPTION) {
                    Ok(()) => log::info!(target: "nat", "Renewed the port forwarding of {protocol} port {port}"),
                    Err(e) => log::info!(target: "nat", "Port forwarding renewal of {protocol} failed: {e}"),
                }
            }
        });
    }

    /// `TryRemovePortForward`.
    pub fn remove(&self) -> Result<(), String> {
        self.protocols
            .iter()
            .try_for_each(|&protocol| self.gateway.remove_port(protocol, self.port).map_err(|e| e.to_string()))
    }
}
