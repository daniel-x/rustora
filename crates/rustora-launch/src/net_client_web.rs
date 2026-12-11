// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The connection of a browser build: a WebTransport session that the page opens. Its bytes and datagrams arrive in
//! callbacks of the event loop, so a parser takes the place of the reader thread.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};

use rustora_net::assets::AssetEndpoint;
use rustora_net::compact::{EntryReceiver, TickSender};
use rustora_net::handshake::HANDSHAKE_PROTOCOL;
use rustora_net::webtransport::{self, Event};
use web_time::Instant;

use super::{Datagrams, NetworkConnection, host_of};

/// Takes the outcome of a connection attempt.
pub type Connected = Box<dyn FnOnce(Result<NetworkConnection, String>)>;

/// The parts of the connection until the server sent the handshake version and the client index.
struct Pending {
    connected: Connected,
    stream: webtransport::PageStream,
    /// The datagrams of a direct session; a relayed session carries only the stream.
    link: Option<webtransport::DatagramLink>,
    received: std::sync::mpsc::Receiver<(i32, Vec<u8>)>,
    datagrams: std::sync::mpsc::Receiver<Vec<u8>>,
}

/// Splits the bytes of the stream into the hello and the frames of the server.
struct Parser {
    buffer: Vec<u8>,
    client_id: Option<i32>,
    pending: Rc<RefCell<Option<Pending>>>,
    packets: Sender<(i32, Vec<u8>)>,
    datagrams: Sender<Vec<u8>>,
    alive: Arc<AtomicBool>,
    server: String,
    /// Where map requests go first: the server of a direct session. A relayed game server serves no maps.
    endpoint: Option<AssetEndpoint>,
}

fn le_i32(bytes: &[u8]) -> i32 {
    i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

impl Parser {
    fn event(&mut self, event: Event) {
        match event {
            Event::Data(bytes) => {
                self.buffer.extend_from_slice(&bytes);
                if let Err(e) = self.parse() {
                    log::warn!(target: "client", "The connection to {} ended: {e}", self.server);
                    self.close(e);
                }
            }
            Event::Datagram(data) => {
                let _ = self.datagrams.send(data);
            }
            Event::Closed(reason) => {
                log::info!(target: "client", "The connection to {} closed: {reason}", self.server);
                self.close(reason);
            }
        }
    }

    fn parse(&mut self) -> Result<(), String> {
        if self.client_id.is_none() {
            if self.buffer.len() < 8 {
                return Ok(());
            }
            let protocol = le_i32(&self.buffer);
            if protocol != HANDSHAKE_PROTOCOL {
                return Err(format!(
                    "Handshake protocol version mismatch. Server={protocol} Client={HANDSHAKE_PROTOCOL}"
                ));
            }
            let client_id = le_i32(&self.buffer[4..]);
            self.buffer.drain(..8);
            self.client_id = Some(client_id);
            self.connected(client_id);
        }
        while self.buffer.len() >= 8 {
            let length = le_i32(&self.buffer);
            if length <= 0 {
                return Err("a frame without data".to_string());
            }
            let end = 8 + length as usize;
            if self.buffer.len() < end {
                break;
            }
            let from = le_i32(&self.buffer[4..]);
            let data = self.buffer[8..end].to_vec();
            self.buffer.drain(..end);
            let _ = self.packets.send((from, data));
        }
        Ok(())
    }

    fn connected(&mut self, client_id: i32) {
        let Some(pending) = self.pending.borrow_mut().take() else { return };
        let mut connection = NetworkConnection::assemble(Box::new(pending.stream), client_id, pending.received, self.alive.clone());
        connection.server = self.server.clone();
        connection.asset_endpoint = self.endpoint.clone();
        connection.datagrams = pending.link.map(|link| Datagrams {
            link,
            received: pending.datagrams,
            ticks: TickSender::default(),
            entries: EntryReceiver::default(),
            ready: false,
            order_latency: 0,
            sent_ack: 0,
            last_sent: Instant::now(),
        });
        match self.endpoint {
            Some(_) => log::info!(target: "client", "Connected over WebTransport to {}.", self.server),
            None => log::info!(target: "client", "Connected through a relay to {}.", self.server),
        }
        (pending.connected)(Ok(connection));
    }

    fn close(&mut self, reason: String) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(pending) = self.pending.borrow_mut().take() {
            (pending.connected)(Err(reason));
        }
    }
}

impl NetworkConnection {
    /// Opens a WebTransport session with the server at `address` (`host:port`) and hands the connection to
    /// `connected` once the server sent the client index. A server that a browser can reach gets a session of its
    /// own, which needs a certificate that the browser trusts. Any other server gets the stream of a session with a
    /// relay server, which connects to it over TCP; the relayed game runs without datagrams, like on TCP.
    pub fn connect_web(address: &str, connected: Connected) {
        let Some(port) = address.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok()) else {
            connected(Err(format!("{address}: no port")));
            return;
        };
        let direct = webtransport::browser_reachable(address);
        let relay = webtransport::RELAY_SERVERS
            .first()
            .and_then(|r| Some((host_of(r), r.rsplit_once(':')?.1.parse::<u16>().ok()?)));
        let pending = Rc::new(RefCell::new(None));
        let (packets, received) = channel();
        let (datagram_sender, datagrams) = channel();
        let mut parser = Parser {
            buffer: Vec::new(),
            client_id: None,
            pending: pending.clone(),
            packets,
            datagrams: datagram_sender,
            alive: Arc::new(AtomicBool::new(true)),
            server: address.to_string(),
            endpoint: direct.then(|| AssetEndpoint {
                host: host_of(address).to_string(),
                port,
                certificate_hash: None,
            }),
        };
        let events = Box::new(move |event| parser.event(event));
        let opened = match relay {
            _ if direct => webtransport::open(host_of(address), port, None, events).map(|(s, l)| (s, Some(l))),
            Some((host, relay_port)) => webtransport::open_relay(host, relay_port, address, events).map(|s| (s, None)),
            None => {
                connected(Err(format!("{address}: no relay server")));
                return;
            }
        };
        let Some((stream, link)) = opened else {
            connected(Err("the page offers no WebTransport sessions".to_string()));
            return;
        };
        *pending.borrow_mut() = Some(Pending {
            connected,
            stream,
            link,
            received,
            datagrams,
        });
    }
}
