// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! A client connection of the server (`OpenRA.Game/Server/Connection.cs`). A reader thread parses packets and
//! answers ping replies, a writer thread drains the send queue and sends pings; everything else goes to the
//! server thread as an [`Event`]. Two blocking threads send each packet as soon as it is queued. The stream is a TCP
//! socket, or an in-memory pipe for a client in the same process.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use rustora_net::order::order_type;
use rustora_net::stream::ByteStream;

/// The largest order packet accepted from a multiplayer client.
pub const MAX_ORDER_LENGTH: i32 = 131072;
pub(crate) const MAX_PING_SAMPLES: usize = 15;
pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(1);

/// Where a client connects from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientOrigin {
    /// A client on the network, at this address.
    Network(SocketAddr),
    /// A client in the same process, connected through an in-memory pipe.
    InProcess,
}

impl ClientOrigin {
    /// The IP address of a network client, mapped IPv4 addresses as IPv4.
    pub fn ip(self) -> Option<std::net::IpAddr> {
        match self {
            ClientOrigin::Network(address) => Some(address.ip().to_canonical()),
            ClientOrigin::InProcess => None,
        }
    }
}

impl std::fmt::Display for ClientOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientOrigin::Network(address) => write!(f, "{address}"),
            ClientOrigin::InProcess => f.write_str("in-process client"),
        }
    }
}

/// Events the listener and connection threads send to the server thread.
pub enum Event {
    /// A new client stream and where it comes from.
    Connect(Box<dyn ByteStream>, ClientOrigin),
    /// A new WebTransport session and its number.
    WebTransport(u64, rustora_net::webtransport::Session),
    /// A map download of a web client: the request URL of the map repository and the writer of the response.
    MapRequest {
        remote: std::net::SocketAddr,
        url: String,
        response: rustora_net::webtransport::AssetResponse,
    },
    /// A datagram of the WebTransport session with this number, and when it arrived in [`run_time`] milliseconds.
    Datagram { session: u64, data: Vec<u8>, received_ms: u64 },
    Packet {
        player_index: i32,
        frame: i32,
        data: Vec<u8>,
        /// When the reader thread received it, in [`run_time`] milliseconds.
        received_ms: u64,
    },
    Ping {
        player_index: i32,
        history: Vec<i32>,
        queue_length: u8,
    },
    Disconnect {
        player_index: i32,
        /// Why the reader thread ended.
        reason: String,
    },
    /// A frame longer than `MAX_ORDER_LENGTH`, which ends the connection.
    OversizedFrame { player_index: i32, length: i32, frame: i32 },
    /// The outcome of a profile lookup: the profile, or why authentication failed.
    Authenticated {
        player_index: i32,
        profile: Result<crate::auth::PlayerProfile, String>,
    },
    /// A fluent message to all clients, from the master server thread.
    MasterServerMessage(String),
    /// Ends the server, from the client process that hosts it.
    Shutdown,
}

/// The server thread's handle of a connection.
pub struct Connection {
    pub player_index: i32,
    pub auth_token: String,
    pub origin: ClientOrigin,
    pub validated: bool,
    pub last_orders_frame: i32,
    pub timeout_message_shown: bool,
    /// The server run time of the last order of the client, for the idle timeout.
    pub last_action: u64,
    /// Whether the client got the idle warning since its last order.
    pub idle_warned: bool,
    /// Why the server drops the client, for the disconnect log line; `None` when the client ends the connection.
    pub drop_reason: Option<String>,
    /// The frames the client sent before its handshake was accepted, up to `forensics::MAX_CAPTURE_BYTES`, for the
    /// capture of a connection that breaks the protocol. `None` once the handshake is accepted.
    pub capture: Option<Vec<u8>>,
    /// The datagrams of a WebTransport client; `None` for a TCP or in-process client.
    pub datagrams: Option<crate::datagrams::DatagramState>,
    connected_at: Instant,
    send: Option<Sender<Vec<u8>>>,
    last_received: Arc<AtomicU64>,
    bytes_received: Arc<AtomicU64>,
    bytes_sent: Arc<AtomicU64>,
}

/// Milliseconds since the server started, the `Game.RunTime` of the server process.
pub fn run_time(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

fn ping_frame(now: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(21);
    v.extend_from_slice(&13i32.to_le_bytes());
    v.extend_from_slice(&0i32.to_le_bytes());
    v.extend_from_slice(&0i32.to_le_bytes());
    v.push(order_type::PING);
    v.extend_from_slice(&(now as i64).to_le_bytes());
    v
}

impl Connection {
    /// Starts the threads of `socket`, which comes from `origin`. The writer thread pings on the stream if
    /// `stream_pings` is set; a WebTransport client gets the pings as datagrams instead.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        player_index: i32,
        auth_token: String,
        socket: Box<dyn ByteStream>,
        origin: ClientOrigin,
        events: Sender<Event>,
        start: Instant,
        is_multiplayer: bool,
        stream_pings: bool,
    ) -> std::io::Result<Connection> {
        let writer_socket = socket.try_clone_stream()?;
        let (send, queue) = channel();
        let last_received = Arc::new(AtomicU64::new(run_time(start)));
        let bytes_received = Arc::new(AtomicU64::new(0));
        let bytes_sent = Arc::new(AtomicU64::new(0));
        let counters = ReadCounters {
            last_received: last_received.clone(),
            bytes: bytes_received.clone(),
        };
        std::thread::Builder::new().name(format!("Client read ({origin})")).spawn(move || {
            let reason = match read_loop(player_index, socket, &events, start, is_multiplayer, &counters) {
                Ok(()) => "oversized frame".to_string(),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => "closed by the client".to_string(),
                Err(e) => e.to_string(),
            };
            let _ = events.send(Event::Disconnect { player_index, reason });
        })?;
        let sent = bytes_sent.clone();
        std::thread::Builder::new()
            .name(format!("Client write ({origin})"))
            .spawn(move || write_loop(writer_socket, &queue, start, &sent, stream_pings))?;
        Ok(Connection {
            player_index,
            auth_token,
            origin,
            validated: false,
            last_orders_frame: 0,
            timeout_message_shown: false,
            last_action: run_time(start),
            idle_warned: false,
            drop_reason: None,
            capture: Some(Vec::new()),
            datagrams: None,
            connected_at: Instant::now(),
            send: Some(send),
            last_received,
            bytes_received,
            bytes_sent,
        })
    }

    /// The bytes received from and sent to the client so far.
    pub fn traffic(&self) -> (u64, u64) {
        (self.bytes_received.load(Ordering::Relaxed), self.bytes_sent.load(Ordering::Relaxed))
    }

    /// Queues `data` for sending; false once the connection is closed.
    pub fn try_send_data(&self, data: Vec<u8>) -> bool {
        self.send.as_ref().is_some_and(|s| s.send(data).is_ok())
    }

    /// Milliseconds since the client connected, the `ConnectionTimer`.
    pub fn connection_timer(&self) -> u64 {
        self.connected_at.elapsed().as_millis() as u64
    }

    /// Milliseconds since the client last sent data.
    pub fn time_since_last_response(&self, start: Instant) -> u64 {
        run_time(start).saturating_sub(self.last_received.load(Ordering::Relaxed))
    }

    /// Counts a datagram from the client that arrived at `received_ms` as a response, like data on the stream.
    pub fn record_response(&self, received_ms: u64) {
        self.last_received.fetch_max(received_ms, Ordering::Relaxed);
    }

    /// Closes the socket after the queued data is sent.
    pub fn dispose(&mut self) {
        self.send = None;
    }
}

/// Sends queued data, and pings while `pings` is set, until the queue is closed or a write fails, then closes the
/// socket, which also ends the read loop.
fn write_loop(mut socket: Box<dyn ByteStream>, queue: &Receiver<Vec<u8>>, start: Instant, sent: &AtomicU64, pings: bool) {
    let mut next_ping = Instant::now() + PING_INTERVAL;
    loop {
        let data = match queue.recv_timeout(next_ping.saturating_duration_since(Instant::now())) {
            Ok(data) => data,
            Err(RecvTimeoutError::Timeout) => {
                next_ping = Instant::now() + PING_INTERVAL;
                if !pings {
                    continue;
                }
                ping_frame(run_time(start))
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        sent.fetch_add(data.len() as u64, Ordering::Relaxed);
        let result = socket.write_all(&data);
        if result.is_err() {
            break;
        }
    }
    socket.shutdown_stream();
}

/// The time of the last data from the client and the count of its bytes, which the reader thread updates.
struct ReadCounters {
    last_received: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
}

fn read_exact_counted(socket: &mut Box<dyn ByteStream>, buf: &mut [u8], start: Instant, counters: &ReadCounters) -> std::io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match socket.read(&mut buf[filled..])? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => {
                filled += n;
                counters.last_received.store(run_time(start), Ordering::Relaxed);
                counters.bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
    }
    Ok(())
}

fn read_loop(
    player_index: i32,
    mut socket: Box<dyn ByteStream>,
    events: &Sender<Event>,
    start: Instant,
    is_multiplayer: bool,
    counters: &ReadCounters,
) -> std::io::Result<()> {
    let mut ping_history = std::collections::VecDeque::with_capacity(MAX_PING_SAMPLES);
    loop {
        let mut header = [0u8; 8];
        read_exact_counted(&mut socket, &mut header, start, counters)?;
        let length = i32::from_le_bytes(header[0..4].try_into().unwrap()) - 4;
        let frame = i32::from_le_bytes(header[4..8].try_into().unwrap());
        if length < 0 || (is_multiplayer && length > MAX_ORDER_LENGTH) {
            let _ = events.send(Event::OversizedFrame {
                player_index,
                length: length.wrapping_add(4),
                frame,
            });
            return Ok(());
        }
        let mut data = vec![0u8; length as usize];
        read_exact_counted(&mut socket, &mut data, start, counters)?;
        if data.len() == 10 && data[0] == order_type::PING {
            if ping_history.len() == MAX_PING_SAMPLES {
                ping_history.pop_front();
            }
            let sent = i64::from_le_bytes(data[1..9].try_into().unwrap());
            ping_history.push_back((run_time(start) as i64 - sent) as i32);
            let _ = events.send(Event::Ping {
                player_index,
                history: ping_history.iter().copied().collect(),
                queue_length: data[9],
            });
        } else {
            let received_ms = run_time(start);
            let _ = events.send(Event::Packet {
                player_index,
                frame,
                data,
                received_ms,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A WebTransport client answers the pings with datagrams and may send nothing on the stream for minutes, in the
    /// lobby and in a game. Its datagrams count as responses, but never move the last response back.
    #[test]
    fn datagrams_count_as_responses() {
        let start = Instant::now();
        let (socket, _client) = rustora_net::stream::pipe();
        let (events, _events) = channel();
        let c = Connection::new(
            1,
            String::new(),
            Box::new(socket),
            ClientOrigin::InProcess,
            events,
            start,
            true,
            false,
        )
        .unwrap();
        c.last_received.store(0, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(50));
        assert!(c.time_since_last_response(start) >= 50);
        c.record_response(run_time(start));
        assert!(c.time_since_last_response(start) < 50);
        c.record_response(0);
        assert!(c.time_since_last_response(start) < 50);
    }
}
