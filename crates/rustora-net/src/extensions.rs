// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora's extensions of the OpenRA protocol. They are immediate orders that OpenRA ignores: an OpenRA server
//! ignores unknown orders of a validated client, and an OpenRA client ignores unknown server orders, which have no
//! subject. So rustora and OpenRA programs still play together, and only rustora programs use the extensions.

use rustora_core::miniyaml::{MiniYaml, MiniYamlNode, nodes_to_string};

/// Client to server: the software of the client, like `rustora 0.1.0`. A client sends it once it is validated, which
/// is when its first lobby information arrives, because an OpenRA server drops a client that sends anything but its
/// handshake response before.
pub const CLIENT_SOFTWARE: &str = "ClientSoftware";
/// Server to clients: the software of each client that announced it.
pub const SYNC_CLIENT_SOFTWARE: &str = "SyncClientSoftware";
/// Client to server, at most once a minute while the user acts in the lobby: the user is present, so a rustora server
/// does not drop the client for being idle.
pub const CLIENT_ACTIVE: &str = "ClientActive";
/// Server to clients, once per second while a game runs: what the server sees of the lag.
pub const LAG_REPORT: &str = "LagReport";

/// The software that a client counts as when it does not announce one.
pub const OPENRA_SOFTWARE: &str = "OpenRA";

/// The `ClientSoftware` text of this program.
pub fn own_software() -> String {
    format!("rustora {}", env!("CARGO_PKG_VERSION"))
}

/// The `SyncClientSoftware` text: `ClientSoftware@<index>: <software>` for each client.
pub fn serialize_client_software(software: &[(i32, String)]) -> String {
    let nodes: Vec<MiniYamlNode> = software
        .iter()
        .map(|(index, s)| MiniYamlNode::with_value_str(format!("ClientSoftware@{index}"), s.clone()))
        .collect();
    nodes_to_string(&nodes)
}

/// The client indices and software of a `SyncClientSoftware` text.
pub fn parse_client_software(text: &str) -> Vec<(i32, String)> {
    MiniYaml::from_str(text, SYNC_CLIENT_SOFTWARE, true)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|n| {
            let index = n.key.strip_prefix("ClientSoftware@")?.parse().ok()?;
            Some((index, n.value.value_str().trim().to_string()))
        })
        .collect()
}

/// The key prefix of the `Latency@<index>: <milliseconds>` nodes that a rustora server adds to the
/// `SyncConnectionQuality` order: the average round trip of each client's pings, from which the server derives its
/// connection quality. OpenRA clients use only the `ConnectionQuality@<index>` nodes of that order.
pub const LATENCY_PREFIX: &str = "Latency@";

/// The `Latency@<index>` node of a client whose pings take `latency_ms` on average.
pub fn latency_node(index: i32, latency_ms: i32) -> MiniYamlNode {
    MiniYamlNode::with_value_str(format!("{LATENCY_PREFIX}{index}"), latency_ms.to_string())
}

/// The client indices and latencies in milliseconds of the `Latency@<index>` nodes of a `SyncConnectionQuality` text.
pub fn parse_latencies(text: &str) -> Vec<(i32, i32)> {
    MiniYaml::from_str(text, "SyncConnectionQuality", true)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|n| {
            let index = n.key.strip_prefix(LATENCY_PREFIX)?.parse().ok()?;
            Some((index, n.value.value_str().trim().parse().ok()?))
        })
        .collect()
}

/// What the server sees of one client.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientLag {
    pub index: i32,
    /// How much later its orders arrive than those of the earliest client, the median of the last frames.
    pub lateness_ms: i32,
    /// The average round trip time of its pings, if known.
    pub ping_ms: Option<i32>,
}

/// The `LagReport` order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LagReport {
    /// The longest time a received packet waited before the server handled it, over the last second.
    pub server_delay_ms: i32,
    pub clients: Vec<ClientLag>,
}

impl LagReport {
    /// `Server: <delay>` and `Client@<index>: <lateness>,<ping>`, with an empty ping if unknown.
    pub fn serialize(&self) -> String {
        let mut nodes = vec![MiniYamlNode::with_value_str("Server", self.server_delay_ms.to_string())];
        for c in &self.clients {
            let ping = c.ping_ms.map_or_else(String::new, |p| p.to_string());
            nodes.push(MiniYamlNode::with_value_str(
                format!("Client@{}", c.index),
                format!("{},{ping}", c.lateness_ms),
            ));
        }
        nodes_to_string(&nodes)
    }

    pub fn parse(text: &str) -> Option<LagReport> {
        let nodes = MiniYaml::from_str(text, LAG_REPORT, true).ok()?;
        let mut report = LagReport::default();
        for n in nodes {
            let value = n.value.value_str().trim();
            if n.key == "Server" {
                report.server_delay_ms = value.parse().ok()?;
            } else if let Some(index) = n.key.strip_prefix("Client@") {
                let (lateness, ping) = value.split_once(',')?;
                report.clients.push(ClientLag {
                    index: index.parse().ok()?,
                    lateness_ms: lateness.trim().parse().ok()?,
                    ping_ms: ping.trim().parse().ok(),
                });
            }
        }
        Some(report)
    }

    pub fn client(&self, index: i32) -> Option<&ClientLag> {
        self.clients.iter().find(|c| c.index == index)
    }
}

/// The lobby commands `ban <target>`, `unban <target>` and `banlist` of a rustora server, for the admin. They are
/// server commands like `kick`, which an OpenRA server answers with "unknown server command".
pub const BAN: &str = "ban";
pub const UNBAN: &str = "unban";
pub const BAN_LIST: &str = "banlist";

/// What a `ban` or `unban` command names: an IP address, or else a nickname.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BanTarget {
    Address(std::net::IpAddr),
    Name(String),
}

impl BanTarget {
    /// The target of a trimmed command argument, or `None` if it is empty.
    pub fn parse(text: &str) -> Option<BanTarget> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        Some(match text.parse() {
            Ok(address) => BanTarget::Address(address),
            Err(_) => BanTarget::Name(text.to_string()),
        })
    }

    /// The text of the target in commands and messages.
    pub fn text(&self) -> String {
        match self {
            BanTarget::Address(address) => address.to_string(),
            BanTarget::Name(name) => name.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latencies_read_back_beside_connection_quality() {
        let nodes = vec![
            MiniYamlNode::with_value_str("ConnectionQuality@0", "Good"),
            latency_node(0, 87),
            MiniYamlNode::with_value_str("ConnectionQuality@2", "Poor"),
            latency_node(2, 1250),
        ];
        assert_eq!(parse_latencies(&nodes_to_string(&nodes)), vec![(0, 87), (2, 1250)]);
        assert_eq!(parse_latencies("ConnectionQuality@0: Good\n"), Vec::new());
    }

    #[test]
    fn texts_read_back() {
        let software = vec![(0, own_software()), (3, "rustora 9.9.9".to_string())];
        assert_eq!(parse_client_software(&serialize_client_software(&software)), software);
        let report = LagReport {
            server_delay_ms: 12,
            clients: vec![
                ClientLag {
                    index: 0,
                    lateness_ms: 0,
                    ping_ms: Some(40),
                },
                ClientLag {
                    index: 2,
                    lateness_ms: 380,
                    ping_ms: None,
                },
            ],
        };
        assert_eq!(LagReport::parse(&report.serialize()), Some(report));
    }

    #[test]
    fn ban_targets() {
        assert_eq!(
            BanTarget::parse(" 10.0.0.7 "),
            Some(BanTarget::Address("10.0.0.7".parse().unwrap()))
        );
        assert_eq!(BanTarget::parse("::1"), Some(BanTarget::Address("::1".parse().unwrap())));
        assert_eq!(BanTarget::parse(" Two Words "), Some(BanTarget::Name("Two Words".to_string())));
        assert_eq!(BanTarget::parse("  "), None);
    }
}
