// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The relay of web clients to game servers that browsers cannot reach, such as OpenRA servers, a rustora addition
//! (`docs/webtransport-protocol.md`). A relay session on the WebTransport path `/relay/<ip>:<port>` gets a TCP
//! connection to that game server, which carries the session's stream both ways. The relay connects only to public
//! addresses that the master server lists for the server's mod and version, and it belongs to the process: relayed
//! games keep running when the server instance that accepted them ends.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustora_net::stream::ByteStream;
use rustora_net::webtransport::RelayRefusal;

/// The most relays of the process.
const MAX_RELAYS: usize = 200;
/// The most relays of one client address.
const MAX_RELAYS_PER_CLIENT: usize = 4;
/// How long the list of the master server is used before it gets fetched again.
const LIST_MAX_AGE: Duration = Duration::from_secs(60);
/// How old the list must be at least to get fetched again for an address that it lacks, e.g. a server that started
/// advertising a moment ago.
const LIST_MIN_AGE: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The game server addresses of the master server and when they were fetched.
#[derive(Default)]
struct Listed {
    addresses: HashSet<SocketAddr>,
    fetched: Option<Instant>,
}

/// The relays of the process.
pub struct Relay {
    list_url: String,
    listed: Mutex<Listed>,
    active: Mutex<HashMap<IpAddr, usize>>,
}

impl Relay {
    fn new(list_url: String) -> Relay {
        Relay {
            list_url,
            listed: Mutex::new(Listed::default()),
            active: Mutex::new(HashMap::new()),
        }
    }

    /// The relay of the process, which takes the game servers of `list_url`, the master server's list of the
    /// server's mod and version. Later calls get the same relay.
    pub fn shared(list_url: &str) -> &'static Relay {
        static RELAY: OnceLock<Relay> = OnceLock::new();
        RELAY.get_or_init(|| Relay::new(list_url.to_string()))
    }

    /// Connects a relay session from `remote` to `target` (`ip:port`) and returns the connection.
    pub fn open(&'static self, remote: SocketAddr, target: &str) -> Result<Box<dyn ByteStream>, RelayRefusal> {
        let target = self.allowed(target).inspect_err(|_| {
            log::info!(target: "server", "Denied a relay from {remote} to {target}");
        })?;
        let slot = self.reserve(remote.ip())?;
        let tcp = TcpStream::connect_timeout(&target, CONNECT_TIMEOUT).map_err(|e| {
            log::info!(target: "server", "Relay from {remote} to {target} failed: {e}");
            RelayRefusal::Unreachable
        })?;
        let _ = tcp.set_nodelay(true);
        log::info!(target: "server", "Relaying {remote} to {target}");
        Ok(Box::new(Relayed {
            tcp,
            _slot: Arc::new(slot),
        }))
    }

    /// The address of `target` if the relay may connect to it: a public address that the master server lists.
    fn allowed(&self, target: &str) -> Result<SocketAddr, RelayRefusal> {
        let address: SocketAddr = target.parse().map_err(|_| RelayRefusal::Denied)?;
        let address = SocketAddr::new(address.ip().to_canonical(), address.port());
        if !is_public(address.ip()) || !self.listed(address) {
            return Err(RelayRefusal::Denied);
        }
        Ok(address)
    }

    /// Whether the master server lists `address`. Fetches the list when it is older than [`LIST_MAX_AGE`], or older
    /// than [`LIST_MIN_AGE`] and lacks `address`. A failed fetch keeps the old list.
    fn listed(&self, address: SocketAddr) -> bool {
        let mut listed = self.listed.lock().unwrap_or_else(|e| e.into_inner());
        let age = listed.fetched.map_or(Duration::MAX, |f| f.elapsed());
        if age < LIST_MAX_AGE && (listed.addresses.contains(&address) || age < LIST_MIN_AGE) {
            return listed.addresses.contains(&address);
        }
        listed.fetched = Some(Instant::now());
        match rustora_net::web::get(&self.list_url).and_then(|text| rustora_net::game_server::parse_game_list(&text)) {
            Ok(games) => {
                listed.addresses = games
                    .iter()
                    .filter_map(|g| g.address.as_deref()?.parse::<SocketAddr>().ok())
                    .map(|a| SocketAddr::new(a.ip().to_canonical(), a.port()))
                    .collect();
            }
            Err(e) => log::warn!(target: "server", "The relay could not fetch the server list: {e}"),
        }
        listed.addresses.contains(&address)
    }

    /// Counts a relay of `client`, unless the client or the process has the most relays already.
    fn reserve(&'static self, client: IpAddr) -> Result<Slot, RelayRefusal> {
        let client = client.to_canonical();
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let total: usize = active.values().sum();
        let count = active.entry(client).or_insert(0);
        if total >= MAX_RELAYS || *count >= MAX_RELAYS_PER_CLIENT {
            if *count == 0 {
                active.remove(&client);
            }
            return Err(RelayRefusal::Busy);
        }
        *count += 1;
        Ok(Slot { relay: self, client })
    }
}

/// Whether `ip` is an address on the internet: not loopback, private, link local, shared, multicast or reserved.
fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b)))
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || first == 0x2001 && v6.segments()[1] == 0x0db8)
        }
    }
}

/// A counted relay of a client; dropping it ends the count.
struct Slot {
    relay: &'static Relay,
    client: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut active = self.relay.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = active.get_mut(&self.client) {
            *count -= 1;
            if *count == 0 {
                active.remove(&self.client);
            }
        }
    }
}

/// The TCP connection of a relay. Its clones share the slot, which ends when the last clone is gone.
struct Relayed {
    tcp: TcpStream,
    _slot: Arc<Slot>,
}

impl Read for Relayed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.tcp.read(buf)
    }
}

impl Write for Relayed {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tcp.flush()
    }
}

impl ByteStream for Relayed {
    fn try_clone_stream(&self) -> std::io::Result<Box<dyn ByteStream>> {
        Ok(Box::new(Relayed {
            tcp: self.tcp.try_clone()?,
            _slot: self._slot.clone(),
        }))
    }

    fn shutdown_stream(&self) {
        self.tcp.shutdown_stream();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay_listing(addresses: &[&str]) -> &'static Relay {
        let relay = Box::leak(Box::new(Relay::new("http://127.0.0.1:9/".to_string())));
        *relay.listed.lock().unwrap() = Listed {
            addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(),
            fetched: Some(Instant::now()),
        };
        relay
    }

    #[test]
    fn relays_only_to_public_listed_addresses() {
        let relay = relay_listing(&["203.0.114.7:1234", "10.0.0.1:1234"]);
        assert_eq!(relay.allowed("203.0.114.7:1234"), Ok("203.0.114.7:1234".parse().unwrap()));
        assert_eq!(relay.allowed("[::ffff:203.0.114.7]:1234"), Ok("203.0.114.7:1234".parse().unwrap()));
        assert_eq!(relay.allowed("203.0.114.7:1235"), Err(RelayRefusal::Denied));
        assert_eq!(relay.allowed("10.0.0.1:1234"), Err(RelayRefusal::Denied));
        assert_eq!(relay.allowed("example.com:1234"), Err(RelayRefusal::Denied));
        assert_eq!(relay.allowed("203.0.114.7"), Err(RelayRefusal::Denied));
    }

    #[test]
    fn public_addresses() {
        for ip in ["203.0.114.7", "91.99.233.204", "2a01:4f8::1"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn limits_the_relays_of_a_client() {
        let relay = relay_listing(&[]);
        let client: IpAddr = "203.0.114.9".parse().unwrap();
        let slots: Vec<Slot> = (0..MAX_RELAYS_PER_CLIENT).map(|_| relay.reserve(client).unwrap()).collect();
        assert!(matches!(relay.reserve(client), Err(RelayRefusal::Busy)));
        assert!(relay.reserve("203.0.114.10".parse().unwrap()).is_ok());
        drop(slots);
        assert!(relay.active.lock().unwrap().is_empty());
        assert!(relay.reserve(client).is_ok());
    }
}
