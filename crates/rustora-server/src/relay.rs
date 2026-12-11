// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The relay of web clients to game servers that browsers cannot reach, such as OpenRA servers, a rustora addition
//! (`docs/webtransport-protocol.md`). A relay session on the WebTransport path `/relay/<ip>:<port>` gets a TCP
//! connection to that game server. The relay connects only to public addresses that the master server lists for the
//! server's mod and version, and it belongs to the process: relayed games keep running when the Server object that
//! accepted them ends.
//!
//! The relay translates between the datagrams of the WebTransport protocol on the client's side and the OpenRA TCP
//! protocol on the game server's side. It plays the server's part of the datagrams: it writes the ticks of the
//! client's batches as order frames to the game server, acknowledges a tick when the game server's `Ack` for it
//! arrives, sends the game server's in-game frames as batch entries and its pings as ping datagrams. Everything else
//! passes through the stream unchanged. It forwards whatever arrives at once, without waiting for more.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use web_time::Instant;

use rustora_net::compact::{self, ClientBatch, ClientDatagram, ServerDatagram};
use rustora_net::order::order_type;
use rustora_net::stream::ByteStream;
use rustora_net::webtransport::{DatagramLink, RelayRefusal, RelaySession};

use rustora_server_core::datagrams::DatagramState;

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
/// The longest frame the relay takes from the game server.
const MAX_SERVER_FRAME: usize = 16 << 20;
/// The longest frame the relay takes from the client.
const MAX_CLIENT_FRAME: usize = 1 << 20;
/// How long the relay waits at most for input when no datagram is due.
const IDLE_WAIT: Duration = Duration::from_secs(1);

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

/// What the threads of a relay session hand to its translator.
enum Input {
    /// The first bytes from the game server: the handshake protocol version and the client index.
    Hello(Vec<u8>),
    /// A frame from the game server: the sending client, the frame number and the data after it.
    Server {
        from: i32,
        frame: i32,
        data: Vec<u8>,
    },
    /// A frame from the client on the stream: the frame number and the data after it.
    Client {
        frame: i32,
        data: Vec<u8>,
    },
    Datagram(Vec<u8>),
    /// One side ended, for this reason.
    End(String),
}

/// Serves a relay session on threads of its own: readers of both streams and of the datagrams, and the translator.
pub fn serve(session: RelaySession) {
    let RelaySession {
        stream,
        datagrams,
        received,
        upstream,
        remote,
    } = session;
    let clones = (|| Ok::<_, std::io::Error>((stream.try_clone_stream()?, upstream.try_clone_stream()?)))();
    let Ok((client_writer, upstream_writer)) = clones else {
        stream.shutdown_stream();
        upstream.shutdown_stream();
        return;
    };
    let (inputs, input) = channel();
    let spawned = spawn_reader("Relay server read", inputs.clone(), move |inputs| read_server(upstream, inputs))
        .and_then(|()| {
            spawn_reader("Relay client read", inputs.clone(), move |inputs| {
                read_client(Box::new(stream), inputs)
            })
        })
        .and_then(|()| {
            spawn_reader("Relay datagrams", inputs, move |inputs| {
                for d in received {
                    if inputs.send(Input::Datagram(d)).is_err() {
                        break;
                    }
                }
                Err("the session ended".to_string())
            })
        });
    let mut translator = Translator {
        client: client_writer,
        upstream: upstream_writer,
        link: datagrams.clone(),
        datagrams: DatagramState::new(0, datagrams),
        unacknowledged: VecDeque::new(),
        order_latency: 0,
    };
    let reason = match spawned {
        Ok(()) => translator.run(&input),
        Err(e) => e.to_string(),
    };
    translator.client.shutdown_stream();
    translator.upstream.shutdown_stream();
    log::info!(target: "server", "Relay of {remote} ended: {reason}");
}

/// Starts a thread that runs `read` and reports how it ended.
fn spawn_reader(
    name: &str,
    inputs: Sender<Input>,
    read: impl FnOnce(&Sender<Input>) -> Result<(), String> + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new().name(name.into()).spawn(move || {
        let reason = read(&inputs).err().unwrap_or_else(|| "closed".to_string());
        let _ = inputs.send(Input::End(reason));
    })?;
    Ok(())
}

fn read_i32(stream: &mut dyn Read, side: &str) -> Result<i32, String> {
    let mut bytes = [0u8; 4];
    stream.read_exact(&mut bytes).map_err(|e| format!("{side}: {e}"))?;
    Ok(i32::from_le_bytes(bytes))
}

/// Reads the frame number and data of a frame whose length field was `length`, which counts both.
fn read_frame(stream: &mut dyn Read, length: i32, max: usize, side: &str) -> Result<(i32, Vec<u8>), String> {
    let length = usize::try_from(length).ok().filter(|l| (4..=max).contains(l));
    let length = length.ok_or_else(|| format!("{side}: a frame of invalid length"))?;
    let frame = read_i32(stream, side)?;
    let mut data = vec![0u8; length - 4];
    stream.read_exact(&mut data).map_err(|e| format!("{side}: {e}"))?;
    Ok((frame, data))
}

/// Reads the game server's stream: the hello, then frames `length, client, frame, data`.
fn read_server(mut stream: Box<dyn ByteStream>, inputs: &Sender<Input>) -> Result<(), String> {
    let mut hello = vec![0u8; 8];
    stream.read_exact(&mut hello).map_err(|e| format!("game server: {e}"))?;
    inputs.send(Input::Hello(hello)).map_err(|e| e.to_string())?;
    loop {
        let length = read_i32(&mut stream, "game server")?;
        let from = read_i32(&mut stream, "game server")?;
        let (frame, data) = read_frame(&mut stream, length, MAX_SERVER_FRAME, "game server")?;
        inputs.send(Input::Server { from, frame, data }).map_err(|e| e.to_string())?;
    }
}

/// Reads the client's stream: frames `length, frame, data`.
fn read_client(mut stream: Box<dyn ByteStream>, inputs: &Sender<Input>) -> Result<(), String> {
    loop {
        let length = read_i32(&mut stream, "client")?;
        let (frame, data) = read_frame(&mut stream, length, MAX_CLIENT_FRAME, "client")?;
        inputs.send(Input::Client { frame, data }).map_err(|e| e.to_string())?;
    }
}

/// A frame from the server to a client: `length, from, frame, data`.
fn server_frame(from: i32, frame: i32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 12);
    out.extend_from_slice(&(data.len() as i32 + 4).to_le_bytes());
    out.extend_from_slice(&from.to_le_bytes());
    out.extend_from_slice(&frame.to_le_bytes());
    out.extend_from_slice(data);
    out
}

/// Appends a frame from a client to the server to `out`: `length, frame, data`.
fn push_client_frame(out: &mut Vec<u8>, frame: i32, data: &[u8]) {
    out.extend_from_slice(&(data.len() as i32 + 4).to_le_bytes());
    out.extend_from_slice(&frame.to_le_bytes());
    out.extend_from_slice(data);
}

/// The translation of one relay session.
struct Translator {
    /// Writes to the client's stream.
    client: Box<dyn ByteStream>,
    /// Writes to the game server.
    upstream: Box<dyn ByteStream>,
    link: DatagramLink,
    datagrams: DatagramState,
    /// The order frames written to the game server that wait for its `Ack`, in order: the tick of a batch, or `None`
    /// for an order frame from the client's stream, whose `Ack` passes through.
    unacknowledged: VecDeque<Option<i32>>,
    /// The game server's order latency, from its last `Ack` of a tick.
    order_latency: i32,
}

impl Translator {
    /// Translates until one side ends; returns why.
    fn run(&mut self, input: &Receiver<Input>) -> String {
        loop {
            let wait = self.time_to_flush();
            let first = match input.recv_timeout(wait) {
                Ok(first) => Some(first),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return "the readers ended".to_string(),
            };
            for i in first.into_iter().chain(input.try_iter()) {
                if let Err(reason) = self.handle(i) {
                    return reason;
                }
            }
            if let Err(reason) = self.flush() {
                return reason;
            }
        }
    }

    fn time_to_flush(&self) -> Duration {
        let due = self
            .datagrams
            .active
            .then(|| self.datagrams.time_to_flush(Instant::now(), 0, Duration::ZERO));
        due.flatten().unwrap_or(IDLE_WAIT)
    }

    fn flush(&mut self) -> Result<(), String> {
        if !self.datagrams.active {
            return Ok(());
        }
        match self.datagrams.flush(self.order_latency, 0, Duration::ZERO, Instant::now()) {
            Some(packet) => self.send_client(&server_frame(0, 0, &packet)),
            None => Ok(()),
        }
    }

    fn send_client(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.client.write_all(bytes).map_err(|e| format!("client: {e}"))
    }

    fn send_server(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.upstream.write_all(bytes).map_err(|e| format!("game server: {e}"))
    }

    fn handle(&mut self, input: Input) -> Result<(), String> {
        match input {
            Input::Hello(bytes) => self.send_client(&bytes),
            Input::Server { from, frame, data } => self.server_frame_in(from, frame, data),
            Input::Client { frame, data } => self.client_frame_in(frame, data),
            Input::Datagram(data) => self.datagram(&data),
            Input::End(reason) => Err(reason),
        }
    }

    /// A frame of the game server: a ping becomes a ping datagram, an `Ack` of a tick the acknowledgement of the next
    /// batch, an in-game frame an entry once the client switched to datagrams. The rest goes over the stream.
    fn server_frame_in(&mut self, from: i32, frame: i32, data: Vec<u8>) -> Result<(), String> {
        if frame == 0 && data.len() == 9 && data[0] == order_type::PING {
            let timestamp = i64::from_le_bytes(data[1..9].try_into().unwrap_or_default());
            self.link.send(
                ServerDatagram::Ping {
                    timestamp: timestamp as u64,
                }
                .encode(),
            );
            return Ok(());
        }
        if frame != 0 && from == 0 && data.len() == 2 && data[0] == order_type::ACK {
            return self.server_ack(frame, data[1]);
        }
        if frame != 0 && self.datagrams.active {
            self.datagrams.push(from, frame, &data, Instant::now());
            return Ok(());
        }
        self.send_client(&server_frame(from, frame, &data))
    }

    /// An `Ack` of `count` order frames for `frame`. The acknowledged ticks get their order latency from it; the
    /// `Ack`s of order frames from the stream pass through.
    fn server_ack(&mut self, frame: i32, count: u8) -> Result<(), String> {
        let mut passed = 0u8;
        for _ in 0..count {
            let Some(Some(tick)) = self.unacknowledged.pop_front() else {
                passed += 1;
                continue;
            };
            let latency = frame - tick;
            if latency != self.order_latency && self.datagrams.has_unsent_ack() {
                self.flush()?;
            }
            self.order_latency = latency;
            self.datagrams.acknowledge(tick, Instant::now());
        }
        if passed == 0 {
            return Ok(());
        }
        self.send_client(&server_frame(0, frame, &[order_type::ACK, passed]))
    }

    /// A frame of the client's stream: a compact packet is a batch, everything else goes to the game server.
    fn client_frame_in(&mut self, frame: i32, data: Vec<u8>) -> Result<(), String> {
        if frame == 0
            && let Some(batch) = compact::from_stream_packet(&data)
        {
            let batch = ClientBatch::decode(batch).map_err(|e| format!("client: a malformed batch ({e})"))?;
            return self.batch(batch);
        }
        if frame != 0 && data.first() != Some(&order_type::SYNC_HASH) {
            self.unacknowledged.push_back(None);
        }
        let mut out = Vec::with_capacity(data.len() + 8);
        push_client_frame(&mut out, frame, &data);
        self.send_server(&out)
    }

    /// A datagram of the client: a pong becomes the answer to the game server's ping, a batch gets translated.
    fn datagram(&mut self, data: &[u8]) -> Result<(), String> {
        match ClientDatagram::decode(data) {
            Ok(ClientDatagram::Pong { timestamp, queue_length }) => {
                let mut ping = vec![order_type::PING];
                ping.extend_from_slice(&(timestamp as i64).to_le_bytes());
                ping.push(queue_length);
                let mut out = Vec::with_capacity(18);
                push_client_frame(&mut out, 0, &ping);
                self.send_server(&out)
            }
            Ok(ClientDatagram::Batch(batch)) => self.batch(batch),
            Err(e) => Err(format!("client: a malformed datagram ({e})")),
        }
    }

    /// A batch of the client: its new ticks go to the game server as order and sync frames. The first batch switches
    /// the in-game frames to datagrams, after a marker on the stream.
    fn batch(&mut self, batch: ClientBatch) -> Result<(), String> {
        if !self.datagrams.active {
            let marker = self.datagrams.marker(self.order_latency);
            self.send_client(&server_frame(0, 0, &marker))?;
        }
        let mut out = Vec::new();
        for tick in self.datagrams.accept(batch) {
            if tick.frame <= 0 || tick.syncs.iter().any(|s| s.frame <= 0) {
                return Err("client: a batch with frames before the game".to_string());
            }
            push_client_frame(&mut out, tick.frame, &tick.order_data());
            self.unacknowledged.push_back(Some(tick.frame));
            for sync in &tick.syncs {
                push_client_frame(&mut out, sync.frame, &sync.data());
            }
        }
        if out.is_empty() {
            return Ok(());
        }
        self.send_server(&out)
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
