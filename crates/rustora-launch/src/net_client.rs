// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The network client: `NetworkConnection` of `OpenRA.Game/Network/Connection.cs`, the lobby orders of
//! `UnitOrders.cs`, and a scripted lobby that matches the C# `RustoraHarness.SetupRemoteLobby`.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};

use rustora_net::assets::AssetEndpoint;
use rustora_net::stream::ByteStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use web_time::Instant;

use rustora_client::game_information::GameInformation;
use rustora_client::local_profile::LocalPlayerProfile;
use rustora_client::replay::ReplayRecorder;
use rustora_core::fieldloader::Color;
use rustora_core::miniyaml::MiniYaml;
use rustora_engine::order_manager::{Connection, Incoming};
use rustora_engine::world::World;
use rustora_fs::Platform;
use rustora_game::moddata::ModData;
use rustora_net::compact::{self, ClientBatch, ClientDatagram, EntryReceiver, ServerBatch, ServerDatagram, SyncReport, Tick, TickSender};
use rustora_net::handshake::{HANDSHAKE_PROTOCOL, HandshakeRequest, HandshakeResponse, ORDERS_PROTOCOL};
use rustora_net::order::{OrderPacket, Packet, RawOrder, hex_dump, order_type};
use rustora_net::session::{Client, ClientState, Session};
use rustora_net::webtransport::{self, DatagramLink};

use crate::skirmish::BotSpec;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the client tries a WebTransport session that the server offers before it stays on TCP.
const WEB_TRANSPORT_TIMEOUT: Duration = Duration::from_secs(3);
/// The shortest time after which the client repeats a batch that the server has not answered.
const MIN_RESEND: Duration = Duration::from_millis(30);
/// The most datagrams of one batch. Further ticks wait for the next batch.
const MAX_DATAGRAMS_PER_BATCH: usize = 4;
/// The longest silence of the server before the client treats the connection as lost. OpenRA and rustora
/// servers ping every client once a second, so only a dead connection stays silent this long. Without it, a
/// connection whose end the client never learns of, for example after a network change, would look alive.
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(30);
/// The log channel of packets that do not follow the protocol, see `rustora_core::log_channels`.
const MALFORMED_PACKETS: &str = "malformed_packets";
/// The received packets kept for the log line of a malformed packet, and the bytes of each.
const RECENT_PACKETS: usize = 64;
const RECENT_BYTES: usize = 32;
/// The bytes of a malformed packet in its log line.
const DUMP_BYTES: usize = 256;

fn read_i32(stream: &mut dyn ByteStream) -> std::io::Result<i32> {
    let mut b = [0u8; 4];
    stream.read_exact(&mut b)?;
    Ok(i32::from_le_bytes(b))
}

/// Reads the handshake version, which must match, and the client index, which a server sends first.
fn read_hello(stream: &mut dyn ByteStream) -> Result<i32, String> {
    let protocol = read_i32(stream).map_err(|e| e.to_string())?;
    if protocol != HANDSHAKE_PROTOCOL {
        return Err(format!(
            "Handshake protocol version mismatch. Server={protocol} Client={HANDSHAKE_PROTOCOL}"
        ));
    }
    read_i32(stream).map_err(|e| e.to_string())
}

/// The silence after which the client logs a gap, to find where a connection stalls.
pub const DIAGNOSTIC_GAP: Duration = Duration::from_secs(5);

/// Reads the rest of a frame of the server after its length: the sender and the data. The data grows as it arrives,
/// so a declared length does not reserve memory by itself.
fn read_frame_after_length(stream: &mut dyn ByteStream, length: i32) -> std::io::Result<(i32, Vec<u8>)> {
    let client = read_i32(stream)?;
    if length <= 0 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut data = Vec::new();
    stream.take(length as u64).read_to_end(&mut data)?;
    if data.len() < length as usize {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok((client, data))
}

/// Reads the frames of the server until the connection ends.
fn receive_loop(mut stream: Box<dyn ByteStream>, packets: std::sync::mpsc::Sender<(i32, Vec<u8>)>) -> std::io::Result<()> {
    let mut last_packet = Instant::now();
    loop {
        let length = read_i32(stream.as_mut())?;
        let gap = last_packet.elapsed();
        if gap > DIAGNOSTIC_GAP {
            log::warn!(target: "client", "The server sent nothing for {:.1} s.", gap.as_secs_f64());
        }
        last_packet = Instant::now();
        let packet = read_frame_after_length(stream.as_mut(), length)?;
        if packets.send(packet).is_err() {
            return Ok(());
        }
    }
}

/// The WebTransport offer of a `HandshakeRequest` packet: the port and the certificate hash, if the server makes one
/// in the compact protocol version of this client.
fn web_transport_offer(from: i32, data: &[u8]) -> Option<(u16, Option<String>)> {
    let Ok(Packet::Orders(packet)) = Packet::parse(from, data) else {
        return None;
    };
    let order = packet.orders.iter().find(|o| o.order_string == "HandshakeRequest")?;
    let request = HandshakeRequest::deserialize(order.target_string.as_deref()?, "HandshakeRequest").ok()?;
    if request.web_transport_protocol != compact::PROTOCOL_VERSION {
        return None;
    }
    let port = u16::try_from(request.web_transport_port).ok().filter(|&p| p != 0)?;
    Some((port, request.web_transport_certificate_hash.filter(|h| !h.is_empty())))
}

/// The host part of `address`: `host:port` or `[ipv6]:port`.
fn host_of(address: &str) -> &str {
    let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
    host.trim_start_matches('[').trim_end_matches(']')
}

/// The datagrams of a WebTransport connection in a game (`rustora_net::compact`): the ticks the server has not
/// acknowledged and the entries accepted from the server.
struct Datagrams {
    link: DatagramLink,
    received: Receiver<Vec<u8>>,
    ticks: TickSender,
    entries: EntryReceiver,
    /// The server's marker arrived on the stream, after the frames it sent there before the switch to datagrams.
    ready: bool,
    order_latency: i32,
    /// The entry acknowledgement of the last batch the client sent.
    sent_ack: u64,
    last_sent: Instant,
}

impl Datagrams {
    fn resend_interval(&self) -> Duration {
        MIN_RESEND.max(self.link.rtt() * 5 / 4)
    }
}

/// `NetworkConnection`: a thread reads packets; orders the client sent wait in queues until the server
/// acknowledges them, because the server does not send a client's own orders back.
pub struct NetworkConnection {
    stream: Box<dyn ByteStream>,
    client_id: i32,
    received: Receiver<(i32, Vec<u8>)>,
    connected: Arc<AtomicBool>,
    sent_orders: VecDeque<Vec<RawOrder>>,
    sent_immediate_orders: VecDeque<Vec<RawOrder>>,
    sent_sync: VecDeque<(i32, i32, u64)>,
    queued_sync: Vec<(i32, i32, u64)>,
    /// The datagrams of a WebTransport connection; `None` for TCP and in-process connections.
    datagrams: Option<Datagrams>,
    /// Frames from compact batches in the form of OpenRA frames, which go before the frames still in `received`.
    injected: VecDeque<(i32, Vec<u8>)>,
    recorder: Option<ReplayRecorder>,
    /// The address of the server, for the log of malformed packets.
    server: String,
    /// The last received packets as sender, length and the start of the data in hex.
    recent: VecDeque<(i32, usize, String)>,
    /// rustora: the asset session of a server that offers WebTransport, which answers the map queries and map
    /// downloads of its lobby.
    asset_endpoint: Option<AssetEndpoint>,
    /// The stream that the connection reads itself, without a thread; see [`NetworkConnection::from_polled_stream`].
    polled: Option<PolledReader>,
}

/// Reads the frames of the server from a stream without a thread of its own, for the browser.
struct PolledReader {
    stream: Box<dyn ByteStream>,
    /// Bytes of a frame that has not arrived in full.
    buffer: Vec<u8>,
    packets: std::sync::mpsc::Sender<(i32, Vec<u8>)>,
}

impl PolledReader {
    /// Hands the frames that arrived to `packets`. Returns false once the stream ended.
    fn pump(&mut self) -> bool {
        let mut chunk = [0u8; 16384];
        let open = loop {
            match self.stream.try_read(&mut chunk) {
                Ok(0) => break false,
                Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break true,
                Err(e) => {
                    log::warn!(target: "client", "The connection ended: {e}");
                    break false;
                }
            }
        };
        while self.buffer.len() >= 8 {
            let length = i32::from_le_bytes([self.buffer[0], self.buffer[1], self.buffer[2], self.buffer[3]]);
            if length <= 0 {
                log::warn!(target: "client", "The connection ended: a frame without data");
                return false;
            }
            let end = 8 + length as usize;
            if self.buffer.len() < end {
                break;
            }
            let from = i32::from_le_bytes([self.buffer[4], self.buffer[5], self.buffer[6], self.buffer[7]]);
            let data = self.buffer[8..end].to_vec();
            self.buffer.drain(..end);
            let _ = self.packets.send((from, data));
        }
        open
    }
}

/// Closes the stream, so the server notices at once that the client left.
impl Drop for NetworkConnection {
    fn drop(&mut self) {
        self.stream.shutdown_stream();
    }
}

impl NetworkConnection {
    /// Connects to `address` and reads the handshake version and the client index.
    pub fn connect(address: &str) -> Result<NetworkConnection, String> {
        NetworkConnection::connect_with_timeout(address, RECEIVE_TIMEOUT)
    }

    /// Connects like [`NetworkConnection::connect`] and treats `receive_timeout` of silence as a lost connection. When
    /// the server's handshake request offers WebTransport, the client opens a session, leaves the TCP connection and
    /// starts over on the session; if that fails, it stays on TCP.
    fn connect_with_timeout(address: &str, receive_timeout: Duration) -> Result<NetworkConnection, String> {
        let addresses: Vec<_> = address.to_socket_addrs().map_err(|e| format!("{address}: {e}"))?.collect();
        let mut stream = addresses
            .iter()
            .find_map(|a| TcpStream::connect_timeout(a, CONNECT_TIMEOUT).ok())
            .ok_or_else(|| format!("Failed to connect to {address}"))?;
        stream.set_nodelay(true).map_err(|e| e.to_string())?;
        stream.set_read_timeout(Some(receive_timeout)).map_err(|e| e.to_string())?;
        let client_id = read_hello(&mut stream)?;
        let first = read_i32(&mut stream)
            .and_then(|length| read_frame_after_length(&mut stream, length))
            .ok();
        let offer = first.as_ref().and_then(|(from, data)| web_transport_offer(*from, data));
        let endpoint = offer.map(|(port, hash)| {
            let host = match &hash {
                Some(_) => stream
                    .peer_addr()
                    .map(|a| a.ip().to_string())
                    .unwrap_or_else(|_| host_of(address).into()),
                None => host_of(address).to_string(),
            };
            AssetEndpoint {
                host,
                port,
                certificate_hash: hash,
            }
        });
        let upgraded = endpoint.as_ref().and_then(|e| {
            NetworkConnection::connect_web_transport(&e.host, e.port, e.certificate_hash.as_deref())
                .inspect_err(|e| log::info!(target: "client", "Staying on TCP: {e}"))
                .ok()
        });
        let mut connection = match upgraded {
            Some(connection) => {
                stream.shutdown_stream();
                connection
            }
            None => NetworkConnection::start(Box::new(stream), client_id, first.into_iter().collect())?,
        };
        connection.server = address.to_string();
        connection.asset_endpoint = endpoint;
        Ok(connection)
    }

    /// Opens a WebTransport session and reads the handshake version and the client index from its stream.
    fn connect_web_transport(host: &str, port: u16, hash: Option<&str>) -> Result<NetworkConnection, String> {
        let (datagrams, received) = channel();
        let session = webtransport::connect(host, port, hash, WEB_TRANSPORT_TIMEOUT, move |d| {
            let _ = datagrams.send(d);
        })?;
        log::info!(target: "client", "Connected over WebTransport to {}.", session.remote);
        let mut connection = NetworkConnection::from_stream(Box::new(session.stream))?;
        connection.datagrams = Some(Datagrams {
            link: session.datagrams,
            received,
            ticks: TickSender::default(),
            entries: EntryReceiver::default(),
            ready: false,
            order_latency: 0,
            sent_ack: 0,
            last_sent: Instant::now(),
        });
        Ok(connection)
    }

    /// Reads the handshake version and the client index from a connected `stream`.
    pub fn from_stream(mut stream: Box<dyn ByteStream>) -> Result<NetworkConnection, String> {
        let client_id = read_hello(stream.as_mut())?;
        NetworkConnection::start(stream, client_id, Vec::new())
    }

    /// Starts the reader thread of `stream`, after the frames already read from it.
    fn start(stream: Box<dyn ByteStream>, client_id: i32, read: Vec<(i32, Vec<u8>)>) -> Result<NetworkConnection, String> {
        let reader = stream.try_clone_stream().map_err(|e| e.to_string())?;
        let (send, received) = channel();
        for packet in read {
            let _ = send.send(packet);
        }
        let connected = Arc::new(AtomicBool::new(true));
        let flag = connected.clone();
        std::thread::spawn(move || {
            match receive_loop(reader, send) {
                Ok(()) => log::info!(target: "client", "The connection closed on the client side."),
                Err(e) => log::warn!(target: "client", "The connection ended: {e}"),
            }
            flag.store(false, Ordering::Relaxed);
        });
        Ok(NetworkConnection::assemble(stream, client_id, received, connected))
    }

    /// A connection whose packets arrive through `received`.
    fn assemble(
        stream: Box<dyn ByteStream>,
        client_id: i32,
        received: Receiver<(i32, Vec<u8>)>,
        connected: Arc<AtomicBool>,
    ) -> NetworkConnection {
        NetworkConnection {
            stream,
            client_id,
            received,
            connected,
            sent_orders: VecDeque::new(),
            sent_immediate_orders: VecDeque::new(),
            sent_sync: VecDeque::new(),
            queued_sync: Vec::new(),
            datagrams: None,
            injected: VecDeque::new(),
            recorder: None,
            server: String::new(),
            recent: VecDeque::new(),
            asset_endpoint: None,
            polled: None,
        }
    }

    /// A connection on `stream` that the client reads in [`NetworkConnection::receive`] instead of on a thread, for
    /// the browser, which has none. The server must have sent the handshake version and the client index already.
    pub fn from_polled_stream(mut stream: Box<dyn ByteStream>) -> Result<NetworkConnection, String> {
        let mut hello = [0u8; 8];
        let mut filled = 0;
        while filled < hello.len() {
            match stream.try_read(&mut hello[filled..]) {
                Ok(0) => return Err("the server closed the connection".to_string()),
                Ok(n) => filled += n,
                Err(e) => return Err(format!("no handshake from the server: {e}")),
            }
        }
        let protocol = i32::from_le_bytes([hello[0], hello[1], hello[2], hello[3]]);
        if protocol != HANDSHAKE_PROTOCOL {
            return Err(format!(
                "Handshake protocol version mismatch. Server={protocol} Client={HANDSHAKE_PROTOCOL}"
            ));
        }
        let client_id = i32::from_le_bytes([hello[4], hello[5], hello[6], hello[7]]);
        let reader = stream.try_clone_stream().map_err(|e| e.to_string())?;
        let (packets, received) = channel();
        let mut connection = NetworkConnection::assemble(stream, client_id, received, Arc::new(AtomicBool::new(true)));
        connection.polled = Some(PolledReader {
            stream: reader,
            buffer: Vec::new(),
            packets,
        });
        Ok(connection)
    }

    /// The asset session of the server, if it offers WebTransport.
    pub fn asset_endpoint(&self) -> Option<&AssetEndpoint> {
        self.asset_endpoint.as_ref()
    }

    /// Logs a packet from client `from` that does not follow the protocol, with the packets before it.
    fn log_malformed(&self, what: &str, from: i32, data: &[u8]) {
        log::warn!(target: MALFORMED_PACKETS,
            "kind=malformed what=\"{what}\" server={} from={from} length={} data={}",
            self.server,
            data.len(),
            hex_dump(data, DUMP_BYTES)
        );
        for (from, length, data) in &self.recent {
            log::warn!(target: MALFORMED_PACKETS, "kind=recent from={from} length={length} data={data}");
        }
    }

    /// `StartRecording`: records the packets to a replay in `directory` once the game starts.
    pub fn start_recording(&mut self, directory: PathBuf, filename: String) {
        self.recorder = Some(ReplayRecorder::new(directory, filename));
    }

    /// The `ReplayRecorder.Metadata` that the replay file ends with.
    pub fn set_replay_metadata(&mut self, info: Arc<Mutex<GameInformation>>) {
        if let Some(r) = &mut self.recorder {
            r.metadata = Some(info);
        }
    }

    fn record(&mut self, client_id: i32, data: &[u8]) {
        if let Some(r) = &mut self.recorder {
            r.receive(client_id, data);
        }
    }

    /// `Send`: a packet followed by the queued sync packets; write errors show up on the reader thread. With
    /// datagrams, the sync packets go with the next tick instead.
    fn send_packet(&mut self, packet: &[u8]) {
        let mut out = Vec::with_capacity(packet.len() + 4);
        out.extend_from_slice(&(packet.len() as i32).to_le_bytes());
        out.extend_from_slice(packet);
        let syncs = if self.datagrams.is_some() {
            Vec::new()
        } else {
            std::mem::take(&mut self.queued_sync)
        };
        for s in syncs {
            let q = Packet::serialize_sync(s.0, s.1, s.2);
            out.extend_from_slice(&(q.len() as i32).to_le_bytes());
            out.extend_from_slice(&q);
            self.sent_sync.push_back(s);
        }
        let _ = self.stream.write_all(&out);
    }

    /// Sends the pending ticks and the entry acknowledgement as datagrams, as many as they need. A tick that alone does
    /// not fit into a datagram goes over the stream, together with the ticks before it.
    fn send_batch(&mut self) {
        let Some(d) = &mut self.datagrams else {
            return;
        };
        let ack = d.entries.ack_seq();
        d.sent_ack = ack;
        d.last_sent = Instant::now();
        let batch = d.ticks.batch(ack);
        let max = d.link.max_size();
        let (mut start, mut sent, mut stream_through) = (0, 0, None);
        loop {
            let first = batch.first && start == 0;
            let (datagram, n) = ClientBatch::encode_limited(ack, first, &batch.ticks[start..], max);
            if n == 0 && start < batch.ticks.len() {
                stream_through = Some(batch.ticks[start].frame);
                start += 1;
            } else {
                d.link.send(datagram);
                sent += 1;
                start += n;
            }
            let done = start == batch.ticks.len() && (sent > 0 || stream_through.is_some());
            if done || sent == MAX_DATAGRAMS_PER_BATCH {
                break;
            }
        }
        let Some(frame) = stream_through else {
            return;
        };
        let batch = d.ticks.take_for_stream_through(frame, ack).encode();
        let mut packet = 0i32.to_le_bytes().to_vec();
        packet.extend(compact::stream_packet(&batch));
        self.send_packet(&packet);
    }

    /// Takes the received datagrams and repeats the last batch when the server has not answered it in time.
    fn pump_datagrams(&mut self) {
        let Some(d) = &mut self.datagrams else {
            return;
        };
        let received: Vec<Vec<u8>> = d.received.try_iter().collect();
        for data in received {
            match ServerDatagram::decode(&data) {
                Ok(ServerDatagram::Batch(batch)) => self.apply_batch(batch, false),
                Ok(ServerDatagram::Ping { timestamp }) => self.send_ping_datagram_response(timestamp),
                Err(e) => self.log_malformed(&e.to_string(), 0, &data),
            }
        }
        let resend = self.datagrams.as_ref().is_some_and(|d| {
            let unanswered = d.ticks.has_pending() || d.entries.ack_seq() != d.sent_ack;
            unanswered && d.last_sent.elapsed() >= d.resend_interval()
        });
        if resend {
            self.send_batch();
        }
    }

    /// Turns a server batch into OpenRA frames: an `Ack` for each tick it acknowledges for the first time, and its
    /// entries in order once the server's marker arrived on the stream.
    fn apply_batch(&mut self, batch: ServerBatch, from_stream: bool) {
        let Some(d) = &mut self.datagrams else {
            return;
        };
        d.ready |= from_stream;
        d.order_latency = batch.order_latency;
        for frame in d.ticks.acknowledge(batch.ack_tick) {
            let mut ack = (frame + d.order_latency).to_le_bytes().to_vec();
            ack.extend_from_slice(&[order_type::ACK, 1]);
            self.injected.push_back((0, ack));
        }
        if !d.ready {
            return;
        }
        for e in d.entries.accept(batch.entries) {
            let mut data = e.frame.to_le_bytes().to_vec();
            data.extend(e.payload.frame_data());
            self.injected.push_back((e.from, data));
        }
    }

    /// The answer to a ping datagram, which goes out on the main thread like the answer to a ping on the stream, so
    /// that slow world ticks show in the latency.
    fn send_ping_datagram_response(&mut self, timestamp: u64) {
        if let Some(d) = &self.datagrams {
            d.link.send(
                ClientDatagram::Pong {
                    timestamp,
                    queue_length: 0,
                }
                .encode(),
            );
        }
    }

    /// The ping reply. The queue length is reported as 0, the server does not use it yet.
    fn send_ping_response(&mut self, timestamp: i64) {
        let mut data = 0i32.to_le_bytes().to_vec();
        data.push(order_type::PING);
        data.extend_from_slice(&timestamp.to_le_bytes());
        data.push(0);
        self.send_packet(&data);
    }

    /// Takes the next thing to process, in the order of `IConnection.Receive`.
    pub fn next_incoming(&mut self) -> Option<Incoming> {
        if let Some(orders) = self.sent_immediate_orders.pop_front() {
            self.record(self.client_id, &Packet::serialize_orders(0, &orders));
            return Some(Incoming::Immediate {
                client_id: self.client_id,
                orders: OrderPacket { frame: 0, orders },
            });
        }
        if let Some((frame, sync_hash, defeat_state)) = self.sent_sync.pop_front() {
            self.record(self.client_id, &Packet::serialize_sync(frame, sync_hash, defeat_state));
            return Some(Incoming::Sync {
                frame,
                sync_hash,
                defeat_state,
            });
        }
        self.pump_datagrams();
        if let Some(reader) = &mut self.polled
            && !reader.pump()
        {
            self.polled = None;
            self.connected.store(false, Ordering::Relaxed);
        }
        loop {
            let (from, data) = match self.injected.pop_front() {
                Some(p) => p,
                None => match self.received.try_recv() {
                    Ok(p) => p,
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => return None,
                },
            };
            if let Some(batch) = self.stream_batch(from, &data) {
                match ServerBatch::decode(batch) {
                    Ok(batch) => self.apply_batch(batch, true),
                    Err(e) => self.log_malformed(&e.to_string(), from, &data),
                }
                continue;
            }
            if self.recent.len() == RECENT_PACKETS {
                self.recent.pop_front();
            }
            self.recent.push_back((from, data.len(), hex_dump(&data, RECENT_BYTES)));
            match Packet::parse(from, &data) {
                Ok(Packet::Disconnect { frame, client_id }) => {
                    self.record(from, &data);
                    return Some(Incoming::Disconnect { client_id, frame });
                }
                Ok(Packet::Sync {
                    frame,
                    sync_hash,
                    defeat_state,
                }) => {
                    self.record(from, &data);
                    return Some(Incoming::Sync {
                        frame,
                        sync_hash,
                        defeat_state,
                    });
                }
                Ok(Packet::TickScale(scale)) => return Some(Incoming::TickScale(scale)),
                Ok(Packet::Ping { timestamp }) => self.send_ping_response(timestamp),
                Ok(Packet::Ack { count, .. }) if count as usize > self.sent_orders.len() => {
                    log::warn!(target: "client", "Ignored an Ack for {count} > {} frames.", self.sent_orders.len());
                    self.log_malformed(&format!("Ack for {count} frames, {} sent", self.sent_orders.len()), from, &data);
                }
                Ok(Packet::Ack { frame, count }) => {
                    let orders: Vec<RawOrder> = self.sent_orders.drain(..count as usize).flatten().collect();
                    self.record(self.client_id, &Packet::serialize_orders(frame, &orders));
                    return Some(Incoming::Orders {
                        client_id: self.client_id,
                        orders: OrderPacket { frame, orders },
                    });
                }
                Ok(Packet::Orders(orders)) => {
                    self.record(from, &data);
                    return Some(if orders.frame == 0 {
                        Incoming::Immediate { client_id: from, orders }
                    } else {
                        Incoming::Orders { client_id: from, orders }
                    });
                }
                Err(e) => {
                    log::warn!(target: "client", "Ignored a malformed packet from client {from} with length {}: {e}", data.len());
                    self.log_malformed(&e.to_string(), from, &data);
                }
            }
        }
    }
}

impl NetworkConnection {
    /// The encoded batch of a compact packet that the server sent on the stream of a WebTransport connection.
    fn stream_batch<'a>(&self, from: i32, data: &'a [u8]) -> Option<&'a [u8]> {
        let frame_zero = data.get(..4) == Some(&[0; 4]);
        (from == 0 && frame_zero && self.datagrams.is_some())
            .then(|| compact::from_stream_packet(&data[4..]))
            .flatten()
    }
}

impl Connection for NetworkConnection {
    fn local_client_id(&self) -> i32 {
        self.client_id
    }

    /// With datagrams, the orders and the queued sync packets go out as the next tick of a batch.
    fn send(&mut self, frame: i32, orders: Vec<RawOrder>) {
        if let Some(d) = &mut self.datagrams {
            let queued = std::mem::take(&mut self.queued_sync);
            let syncs = queued
                .iter()
                .map(|&(frame, sync_hash, defeat_state)| SyncReport {
                    frame,
                    sync_hash,
                    defeat_state,
                })
                .collect();
            self.sent_sync.extend(queued);
            d.ticks.push(Tick {
                frame,
                orders: orders.clone(),
                syncs,
            });
            self.sent_orders.push_back(orders);
            self.send_batch();
            return;
        }
        let packet = Packet::serialize_orders(frame, &orders);
        self.sent_orders.push_back(orders);
        self.send_packet(&packet);
    }

    fn send_immediate(&mut self, orders: Vec<RawOrder>) {
        let packet = Packet::serialize_orders(0, &orders);
        self.sent_immediate_orders.push_back(orders);
        self.send_packet(&packet);
    }

    /// Sync packets go out together with the next orders.
    fn send_sync(&mut self, frame: i32, sync_hash: i32, defeat_state: u64) {
        self.queued_sync.push((frame, sync_hash, defeat_state));
    }

    fn receive(&mut self, _net_frame_number: i32) -> Vec<Incoming> {
        std::iter::from_fn(|| self.next_incoming()).collect()
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }
}

/// How `join_game` behaves in the lobby.
#[derive(Clone, Debug)]
pub struct JoinOptions {
    pub name: String,
    pub color: Color,
    pub password: String,
    pub bots: Vec<BotSpec>,
    /// With bots: the number of human clients to wait for before setting up the game.
    pub wait_clients: usize,
    /// The name of a save the server should load instead of following the lobby script.
    pub load_game: Option<String>,
    /// The mod of the game, `ra` by default.
    pub mod_id: String,
    /// `Game.LocalPlayerProfile`, which identifies the player to the server. Without it the player is anonymous.
    pub local_profile: Option<Arc<LocalPlayerProfile>>,
}

impl Default for JoinOptions {
    fn default() -> Self {
        JoinOptions {
            name: "Commander".to_string(),
            color: Color::from_argb(255, 0x7C, 0xD2, 0xF2),
            password: String::new(),
            bots: Vec::new(),
            wait_clients: 1,
            load_game: None,
            mod_id: "ra".to_string(),
            local_profile: None,
        }
    }
}

/// A game that has started.
pub struct JoinedGame {
    pub world: Rc<World>,
    pub connection: NetworkConnection,
    pub is_host: bool,
}

/// The lobby commands of the test client, the same as those of the C# `RustoraHarness.SetupRemoteLobby`.
struct LobbyScript<'a> {
    options: &'a JoinOptions,
    client_id: i32,
    stage: u8,
}

impl LobbyScript<'_> {
    fn others_ready_to_start(&self, lobby: &Session) -> bool {
        lobby.non_bot_clients().count() >= self.options.wait_clients
            && lobby
                .non_bot_clients()
                .all(|c| c.index == self.client_id || (c.is_observer() && c.state != ClientState::Invalid))
    }

    fn commands(&mut self, lobby: &Session) -> Vec<String> {
        if lobby.client_with_index(self.client_id).is_none() {
            return Vec::new();
        }
        if self.options.bots.is_empty() {
            if self.stage > 0 {
                return Vec::new();
            }
            self.stage = 1;
            return vec!["spectate".to_string(), "state NotReady".to_string()];
        }
        match self.stage {
            0 if self.others_ready_to_start(lobby) => {
                self.stage = 1;
                let mut out = vec!["option gamespeed default".to_string(), "spectate".to_string()];
                for b in &self.options.bots {
                    out.push(format!("slot_bot {} {} {}", b.slot, self.client_id, b.bot));
                }
                out
            }
            1 if lobby.clients.iter().filter(|c| c.is_bot()).count() >= self.options.bots.len() => {
                self.stage = 2;
                let mut out = Vec::new();
                for b in &self.options.bots {
                    let Some(c) = lobby.client_in_slot(&b.slot) else {
                        continue;
                    };
                    if let Some(f) = &b.faction {
                        out.push(format!("faction {} {f}", c.index));
                    }
                    if let Some(s) = b.spawn {
                        out.push(format!("spawn {} {s}", c.index));
                    }
                }
                out.push("state Ready".to_string());
                out
            }
            _ => Vec::new(),
        }
    }
}

/// `UnitOrders.ProcessOrder` for `HandshakeRequest`.
pub fn handshake_response(md: &ModData, request: &str, options: &JoinOptions) -> Result<RawOrder, String> {
    let request = HandshakeRequest::deserialize(request, "HandshakeRequest").map_err(|e| e.to_string())?;
    let color = options.color;
    let profile = options.local_profile.as_deref();
    let fingerprint = profile.and_then(LocalPlayerProfile::fingerprint);
    let auth_signature = match (&request.auth_token, profile) {
        (Some(token), Some(profile)) if fingerprint.is_some() => profile.sign(token),
        _ => None,
    };
    let response = HandshakeResponse {
        mod_id: Some(md.manifest.id.clone()),
        version: Some(md.manifest.metadata.version.clone()),
        password: Some(options.password.clone()),
        orders_protocol: ORDERS_PROTOCOL,
        fingerprint,
        auth_signature,
        client: Client {
            name: Some(options.name.clone()),
            preferred_color: color,
            color,
            faction: Some("Random".to_string()),
            state: ClientState::Invalid,
            ..Default::default()
        },
    };
    Ok(RawOrder {
        is_immediate: true,
        ..RawOrder::handshake("HandshakeResponse", &response.serialize())
    })
}

/// The `SaveLastOrdersFrame` and `SaveSyncFrame` of a `StartGame` order, if it starts a game save.
pub fn parse_game_save_frames(order: &RawOrder) -> Option<(i32, i32)> {
    let text = order.target_string.as_deref().filter(|t| !t.is_empty())?;
    let nodes = MiniYaml::from_str(text, &order.order_string, true).ok()?;
    let frame = |key: &str| nodes.iter().find(|n| n.key == key)?.value.value_str().parse().ok();
    Some((frame("SaveLastOrdersFrame")?, frame("SaveSyncFrame")?))
}

/// Applies a lobby order from the server. Returns true on `StartGame`, an error on a rejection.
fn process_lobby_order(
    md: &ModData,
    connection: &mut NetworkConnection,
    lobby: &mut Session,
    options: &JoinOptions,
    order: &RawOrder,
) -> Result<bool, String> {
    let text = order.target_string.as_deref().unwrap_or("");
    let parse = |t: &str| Session::deserialize(t, &order.order_string).map_err(|e| e.to_string());
    match order.order_string.as_str() {
        "HandshakeRequest" => connection.send_immediate(vec![handshake_response(md, text, options)?]),
        "ServerError" | "AuthenticationError" => return Err(format!("{}: {text}", order.order_string)),
        "SyncInfo" => *lobby = parse(text)?,
        "SyncLobbyClients" => lobby.clients = parse(text)?.clients,
        "SyncLobbySlots" => lobby.slots = parse(text)?.slots,
        "SyncLobbyGlobalSettings" => lobby.global_settings = parse(text)?.global_settings,
        "StartGame" => return Ok(true),
        _ => {}
    }
    Ok(false)
}

/// Connects to a server, follows the lobby script until the game starts and loads the world.
pub fn join_game(engine: &Path, support: &str, address: &str, options: &JoinOptions) -> Result<JoinedGame, String> {
    let md = ModData::load(Platform::new(engine, support), &options.mod_id).map_err(|e| e.to_string())?;
    let mut connection = NetworkConnection::connect(address)?;
    let mut lobby = Session::default();
    let mut script = LobbyScript {
        options,
        client_id: connection.local_client_id(),
        stage: 0,
    };
    let mut load_requested = false;
    let mut software_announced = false;
    loop {
        let Some(incoming) = connection.next_incoming() else {
            if !connection.is_connected() {
                return Err("Connection lost in the lobby".to_string());
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        let Incoming::Immediate { client_id: 0, orders } = incoming else {
            continue;
        };
        for order in &orders.orders {
            if process_lobby_order(&md, &mut connection, &mut lobby, options, order)? {
                let uid = lobby.global_settings.map.clone().ok_or("lobby has no map")?;
                let package = crate::find_map(engine, support, &options.mod_id, &uid).ok_or_else(|| format!("map {uid} not found"))?;
                let is_host = lobby.client_with_index(connection.local_client_id()).is_some_and(|c| c.is_admin);
                let (world, _, _) = crate::load_world(engine, support, package, lobby, false);
                if let Some((last_frame, last_sync_frame)) = parse_game_save_frames(order) {
                    world.begin_loading_game_save(last_frame, last_sync_frame);
                }
                return Ok(JoinedGame {
                    world,
                    connection,
                    is_host,
                });
            }
        }
        if !software_announced && lobby.client_with_index(connection.local_client_id()).is_some() {
            software_announced = true;
            let software = rustora_net::extensions::own_software();
            connection.send_immediate(vec![RawOrder::from_target_string(
                rustora_net::extensions::CLIENT_SOFTWARE,
                &software,
                true,
            )]);
        }
        if let Some(save) = &options.load_game {
            if !load_requested && lobby.client_with_index(connection.local_client_id()).is_some() {
                load_requested = true;
                connection.send_immediate(vec![
                    RawOrder::from_target_string("LoadGameSave", save, true),
                    RawOrder::command("state Ready"),
                ]);
            }
            continue;
        }
        for command in script.commands(&lobby) {
            connection.send_immediate(vec![RawOrder::command(&command)]);
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[path = "net_client_web.rs"]
mod web;
#[cfg(target_arch = "wasm32")]
pub use web::Connected;

#[cfg(test)]
mod tests {
    use super::*;
    use rustora_net::session::Slot;

    #[test]
    fn a_silent_server_counts_as_a_lost_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.write_all(&HANDSHAKE_PROTOCOL.to_le_bytes()).unwrap();
            socket.write_all(&1i32.to_le_bytes()).unwrap();
            std::thread::sleep(Duration::from_secs(2));
            socket
        });
        let connection = NetworkConnection::connect_with_timeout(&address, Duration::from_millis(300)).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        assert!(!connection.is_connected());
        drop(server.join().unwrap());
    }

    fn lobby_with_host() -> Session {
        let mut lobby = Session {
            clients: vec![Client {
                index: 0,
                is_admin: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        lobby.slots.insert(
            "Multi0".to_string(),
            Slot {
                player_reference: "Multi0".to_string(),
                ..Default::default()
            },
        );
        lobby
    }

    #[test]
    fn host_waits_for_clients_then_adds_bots_then_readies() {
        let options = JoinOptions {
            bots: vec![BotSpec {
                slot: "Multi0".to_string(),
                bot: "normal".to_string(),
                faction: Some("russia".to_string()),
                spawn: None,
            }],
            wait_clients: 2,
            ..Default::default()
        };
        let mut script = LobbyScript {
            options: &options,
            client_id: 0,
            stage: 0,
        };
        let mut lobby = lobby_with_host();
        assert!(script.commands(&lobby).is_empty());
        lobby.clients.push(Client {
            index: 1,
            state: ClientState::NotReady,
            ..Default::default()
        });
        assert_eq!(script.commands(&lobby).last().map(String::as_str), Some("slot_bot Multi0 0 normal"));
        lobby.clients.push(Client {
            index: 2,
            bot: Some("normal".to_string()),
            slot: Some("Multi0".to_string()),
            ..Default::default()
        });
        assert_eq!(script.commands(&lobby), ["faction 2 russia", "state Ready"]);
        assert!(script.commands(&lobby).is_empty());
    }

    #[test]
    fn follower_spectates_once() {
        let options = JoinOptions::default();
        let mut script = LobbyScript {
            options: &options,
            client_id: 0,
            stage: 0,
        };
        let lobby = lobby_with_host();
        assert_eq!(script.commands(&lobby), ["spectate", "state NotReady"]);
        assert!(script.commands(&lobby).is_empty());
    }
}
