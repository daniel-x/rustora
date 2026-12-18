// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Drives the `rustora-server` binary over TCP, and the single player server in a thread through an in-memory pipe,
//! with raw protocol clients, on the mod data of `data/`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use rsa::RsaPrivateKey;
use rsa::traits::PublicKeyParts;
use rustora_client::crypto_util;
use rustora_core::world_types::CPos;
use rustora_net::binary::Reader;
use rustora_net::compact::{self, ClientBatch, ClientDatagram, Payload, ServerBatch, ServerDatagram, Tick};
use rustora_net::extensions;
use rustora_net::handshake::{HandshakeRequest, HandshakeResponse, ORDERS_PROTOCOL};
use rustora_net::lobby_setup::{BotSetup, InitialLobby, LobbySetup, SlotSetup};
use rustora_net::order::{RawOrder, RawTarget, order_type};
use rustora_net::session::{Client, ClientState, Session};
use rustora_net::stream::ByteStream;
use rustora_net::webtransport::{self, RelayRefusal, RelaySession, SessionHandler};
use rustora_server_core::mod_info::ServerMod;
use rustora_server_core::server::{LocalConnector, Server, ServerSettings, ServerType};

const MAP: &str = "ore-lord.oramap";

fn engine_dir() -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
    p.join("mods/ra/mod.yaml").exists().then_some(p)
}

/// A `rustora-server` process, started the way a client or an operator starts it. It is killed when dropped.
struct ServerProcess {
    child: Child,
    port: u16,
    /// The support directory that the test gave the server.
    support: PathBuf,
    /// The lines of the server's standard output so far, printed when the test fails.
    output: Arc<Mutex<Vec<String>>>,
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            let output = self.output.lock().unwrap_or_else(|e| e.into_inner());
            eprintln!("rustora-server output of the failed test:\n{}", output.join("\n"));
            let logs = self.support.join("rustora").join("Logs");
            for entry in std::fs::read_dir(&logs).into_iter().flatten().flatten() {
                let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
                eprintln!("{}:\n{text}", entry.path().display());
            }
        }
    }
}

/// How long a server may take to start, generous for machines under load.
const STARTUP_PATIENCE: Duration = Duration::from_secs(120);

/// Starts the server binary on a port that the system chooses, with a test map, a fixed seed and a new temporary
/// support directory; `args` come after these and can override them. Returns once the server announced its port,
/// which it does when it accepts players.
fn start_server(engine: &Path, args: &[&str]) -> ServerProcess {
    static STARTED: AtomicUsize = AtomicUsize::new(0);
    let n = STARTED.fetch_add(1, Ordering::Relaxed);
    let support = std::env::temp_dir().join(format!("rustora-server-test-{}-{n}", std::process::id()));
    let support = args
        .iter()
        .position(|a| *a == "--support-dir")
        .and_then(|i| args.get(i + 1))
        .map_or(support, PathBuf::from);
    let mut child = Command::new(env!("CARGO_BIN_EXE_rustora-server"))
        .arg("--engine-dir")
        .arg(engine)
        .arg("--support-dir")
        .arg(&support)
        .args(["--port", "0", "--map", MAP, "--seed", "7", "--enable-singleplayer"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start rustora-server");
    let stdout = child.stdout.take().expect("piped stdout");
    let (send, receive) = std::sync::mpsc::channel();
    let output = Arc::new(Mutex::new(Vec::new()));
    let lines = output.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            lines.lock().unwrap_or_else(|e| e.into_inner()).push(line.clone());
            if let Some(port) = line.strip_prefix("Listening on port ").and_then(|p| p.trim().parse::<u16>().ok()) {
                let _ = send.send(port);
            }
        }
    });
    let port = receive.recv_timeout(STARTUP_PATIENCE).expect("the server announces its port");
    ServerProcess {
        child,
        port,
        support,
        output,
    }
}

/// One packet from the server.
struct Frame {
    client: i32,
    frame: i32,
    data: Vec<u8>,
}

/// The fingerprint and key a client authenticates with.
type Identity = (String, RsaPrivateKey);

/// A single player server in a thread of the test, ended when dropped.
struct SinglePlayerServer {
    connector: LocalConnector,
    support: PathBuf,
}

impl Drop for SinglePlayerServer {
    fn drop(&mut self) {
        self.connector.shutdown();
    }
}

/// Starts a single player server with the test map and seed, in the support directory `support`.
fn single_player_server(engine: &Path, support: &Path, initial_lobby: InitialLobby) -> SinglePlayerServer {
    let settings = ServerSettings {
        server_type: ServerType::SinglePlayer,
        map: Some(MAP.to_string()),
        seed: Some(7),
        support_dir: support.to_path_buf(),
        initial_lobby,
        ..Default::default()
    };
    let (engine_dir, support_dir) = (engine.to_path_buf(), support.to_string_lossy().into_owned());
    let (send, receive) = channel();
    std::thread::spawn(move || {
        let game_mod = ServerMod::load(&engine_dir, &support_dir, "ra", &[]).expect("load the mod");
        let mut server = Server::new(settings, game_mod).expect("start the server");
        let _ = send.send(server.local_connector());
        server.run();
    });
    let connector = receive.recv_timeout(STARTUP_PATIENCE).expect("the server starts");
    SinglePlayerServer {
        connector,
        support: support.to_path_buf(),
    }
}

/// The uid of the test map.
fn test_map_uid(engine: &Path) -> String {
    let support = std::env::temp_dir().join(format!("rustora-uid-test-{}", std::process::id()));
    let mut game_mod = ServerMod::load(engine, &support.to_string_lossy(), "ra", &[]).expect("load the mod");
    game_mod.resolve_map(MAP).expect("the test map exists")
}

/// How long a test client waits for the next packet.
const READ_PATIENCE: Duration = Duration::from_secs(10);

struct TestClient {
    identity: Option<Identity>,
    /// The name in the handshake, `Player<index>` when unset.
    name: Option<String>,
    stream: Box<dyn ByteStream>,
    received: Receiver<Frame>,
    index: i32,
    lobby: Session,
    messages: Vec<String>,
    frames: Vec<Frame>,
    /// The handshake request of the server.
    request: Option<HandshakeRequest>,
    /// The pings that came on the stream.
    stream_pings: usize,
}

/// Closes the stream, so the server notices at once that the client left.
impl Drop for TestClient {
    fn drop(&mut self) {
        self.stream.shutdown_stream();
    }
}

fn read_frame(stream: &mut dyn ByteStream) -> Option<Frame> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header).ok()?;
    let length = i32::from_le_bytes(header[0..4].try_into().unwrap());
    let client = i32::from_le_bytes(header[4..8].try_into().unwrap());
    let mut body = vec![0u8; length as usize];
    stream.read_exact(&mut body).ok()?;
    Some(Frame {
        client,
        frame: i32::from_le_bytes(body[0..4].try_into().unwrap()),
        data: body[4..].to_vec(),
    })
}

impl TestClient {
    fn connect(port: u16) -> TestClient {
        let deadline = Instant::now() + Duration::from_secs(60);
        let stream = loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => panic!("connect: {e}"),
            }
        };
        stream.set_nodelay(true).unwrap();
        TestClient::from_stream(Box::new(stream))
    }

    /// Reads the handshake version and the client index; a thread reads the packets after that.
    fn from_stream(mut stream: Box<dyn ByteStream>) -> TestClient {
        let mut hello = [0u8; 8];
        stream.read_exact(&mut hello).unwrap();
        assert_eq!(i32::from_le_bytes(hello[0..4].try_into().unwrap()), 7);
        let mut reader = stream.try_clone_stream().unwrap();
        let (send, received) = channel();
        std::thread::spawn(move || {
            while let Some(frame) = read_frame(reader.as_mut()) {
                if send.send(frame).is_err() {
                    break;
                }
            }
        });
        TestClient {
            identity: None,
            name: None,
            stream,
            received,
            index: i32::from_le_bytes(hello[4..8].try_into().unwrap()),
            lobby: Session::default(),
            messages: Vec::new(),
            frames: Vec::new(),
            request: None,
            stream_pings: 0,
        }
    }

    fn send_packet(&mut self, frame: i32, data: &[u8]) {
        let mut out = (data.len() as i32 + 4).to_le_bytes().to_vec();
        out.extend_from_slice(&frame.to_le_bytes());
        out.extend_from_slice(data);
        self.stream.write_all(&out).unwrap();
    }

    fn command(&mut self, text: &str) {
        self.send_packet(0, &RawOrder::command(text).serialize());
    }

    fn read_frame(&mut self) -> Option<Frame> {
        self.received.recv_timeout(READ_PATIENCE).ok()
    }

    /// Applies server orders until `done` holds. Returns false if the server closes the connection first.
    fn pump(&mut self, version: &str, mut done: impl FnMut(&TestClient) -> bool) -> bool {
        while !done(self) {
            let Some(frame) = self.read_frame() else {
                return false;
            };
            if frame.frame != 0 {
                self.frames.push(frame);
                continue;
            }
            if frame.data.first() == Some(&order_type::PING) {
                self.stream_pings += 1;
                continue;
            }
            let mut r = Reader::new(&frame.data);
            while r.remaining() > 0 {
                let Ok(Some(order)) = RawOrder::deserialize(&mut r) else {
                    break;
                };
                self.apply(&order, version);
            }
        }
        true
    }

    fn apply(&mut self, order: &RawOrder, version: &str) {
        let text = order.target_string.clone().unwrap_or_default();
        match order.order_string.as_str() {
            "HandshakeRequest" => {
                let request = HandshakeRequest::deserialize(&text, "test").unwrap();
                assert_eq!(request.mod_id.as_deref(), Some("ra"));
                self.request = Some(request.clone());
                let auth_signature = self
                    .identity
                    .as_ref()
                    .map(|(_, key)| sign(key, request.auth_token.as_deref().unwrap_or("")));
                let response = HandshakeResponse {
                    fingerprint: self.identity.as_ref().map(|(f, _)| f.clone()),
                    auth_signature,
                    mod_id: request.mod_id,
                    version: Some(version.to_string()),
                    orders_protocol: ORDERS_PROTOCOL,
                    client: Client {
                        name: Some(self.name.clone().unwrap_or_else(|| format!("Player{}", self.index))),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let order = RawOrder::handshake("HandshakeResponse", &response.serialize());
                self.send_packet(0, &order.serialize());
            }
            "SyncInfo" => self.lobby = Session::deserialize(&text, "test").unwrap(),
            "SyncLobbyClients" => self.lobby.clients = Session::deserialize(&text, "test").unwrap().clients,
            "SyncLobbySlots" => self.lobby.slots = Session::deserialize(&text, "test").unwrap().slots,
            "StartGame" => self.messages.push(format!("StartGame {text}")),
            _ => self.messages.push(text),
        }
    }

    fn joined(&self) -> bool {
        self.lobby.client_with_index(self.index).is_some()
    }

    fn got(&self, message: &str) -> bool {
        self.messages.iter().any(|m| m.contains(message))
    }

    /// Whether a fluent message with `key` and an argument value `value` arrived.
    fn got_with(&self, key: &str, value: &str) -> bool {
        self.messages
            .iter()
            .any(|m| m.contains(key) && m.lines().any(|l| l.trim() == format!("Value: {value}")))
    }
}

const VERSION: &str = "release-20250330";

fn sign(key: &RsaPrivateKey, data: &str) -> String {
    crypto_util::sign(key, data).unwrap()
}

/// A web server for one kind of answer; returns its URL and the requests as `first line` and body.
fn start_http_stub(answer: impl Into<Vec<u8>>) -> (String, std::sync::mpsc::Receiver<(String, String)>) {
    let answer: Vec<u8> = answer.into();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (send, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            let (head, body) = loop {
                let n = stream.read(&mut buf).unwrap();
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break (head.to_string(), body.to_string());
                    }
                }
            };
            let first = head.lines().next().unwrap_or("").to_string();
            let _ = send.send((first, body));
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&answer).unwrap();
        }
    });
    (url, requests)
}

/// A key and the answer of the player database for it. The client code encodes the key like OpenRA, as the forum
/// stores it.
fn identity() -> (Identity, String) {
    let key = crypto_util::generate_key(1024).unwrap();
    let (modulus, exponent) = (key.n().to_bytes_be(), key.e().to_bytes_be());
    let pem = crypto_util::encode_pem_public_key(&modulus, &exponent);
    let fingerprint = crypto_util::public_key_fingerprint(&modulus, &exponent);
    let public_key = base64::engine::general_purpose::STANDARD.encode(pem);
    let yaml = format!(
        "Player:\n\tFingerprint: {fingerprint}\n\tPublicKey: {public_key}\n\tKeyRevoked: False\n\tProfileID: 42\n\tProfileName: Tester\n"
    );
    ((fingerprint, key), yaml)
}

fn join(port: u16) -> TestClient {
    let mut c = TestClient::connect(port);
    assert!(c.pump(VERSION, TestClient::joined), "client was not accepted");
    c
}

#[test]
fn wrong_version_is_rejected() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let port = server.port;
    let mut c = TestClient::connect(port);
    assert!(!c.pump("other-version", TestClient::joined));
    assert!(c.got("notification-incompatible-version"), "{:?}", c.messages);
}

#[test]
fn wrong_password_is_rejected() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &["--password", "secret"]);
    let port = server.port;
    let mut c = TestClient::connect(port);
    assert!(!c.pump(VERSION, TestClient::joined));
    assert!(c.got("notification-requires-password"), "{:?}", c.messages);
}

#[test]
fn lobby_has_map_settings_and_only_the_admin_changes_them() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let port = server.port;
    let mut admin = join(port);
    let mut other = join(port);
    let client = |c: &TestClient, i: i32| c.lobby.client_with_index(i).cloned().unwrap();
    assert!(client(&admin, admin.index).is_admin);
    assert!(!client(&other, other.index).is_admin);

    let options = &other.lobby.global_settings.lobby_options;
    for (id, value) in [
        ("gamespeed", "default"),
        ("fog", "True"),
        ("explored", "False"),
        ("cheats", "False"),
        ("startingcash", "5000"),
    ] {
        assert_eq!(options.get(id).and_then(|o| o.value.as_deref()), Some(value), "option {id}");
    }

    other.command("slot_bot Multi0 1 normal");
    assert!(other.pump(VERSION, |c| c.got("notification-requires-host")));
    other.command("option crates False");
    assert!(other.pump(VERSION, |c| c.got("notification-admin-change-configuration")));
    other.command("no_such_command");
    assert!(other.pump(VERSION, |c| c.got("notification-unknown-server-command")));

    assert!(admin.pump(VERSION, |c| c.lobby.client_in_slot("Multi1").is_some()));
    other.command("spectate");
    assert!(admin.pump(VERSION, |c| c.lobby.client_in_slot("Multi1").is_none()));
    admin.command("slot_bot Multi1 0 no_such_bot");
    assert!(admin.pump(VERSION, |c| c.got("notification-invalid-bot-type")));
    admin.command("slot_bot Multi1 0 normal");
    assert!(admin.pump(VERSION, |c| c.lobby.client_in_slot("Multi1").is_some_and(Client::is_bot)));
}

#[test]
fn leaving_admin_hands_over_and_removes_bots() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let port = server.port;
    let mut admin = join(port);
    let mut other = join(port);
    assert!(admin.pump(VERSION, |c| c.lobby.client_in_slot("Multi1").is_some()));
    other.command("spectate");
    assert!(admin.pump(VERSION, |c| c.lobby.client_in_slot("Multi1").is_none()));
    admin.command("slot_bot Multi1 0 normal");
    assert!(other.pump(VERSION, |c| c.lobby.client_in_slot("Multi1").is_some_and(Client::is_bot)));
    drop(admin);
    let index = other.index;
    assert!(other.pump(VERSION, |c| c.lobby.client_with_index(index).is_some_and(|x| x.is_admin)));
    assert!(other.lobby.clients.iter().all(|c| !c.is_bot()));
}

#[test]
fn game_start_sends_empty_frames_and_acks_orders() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let port = server.port;
    let mut a = join(port);
    let mut b = join(port);
    b.command("spectate");
    b.command("state NotReady");
    let b_index = b.index;
    assert!(a.pump(VERSION, |c| {
        c.lobby
            .client_with_index(b_index)
            .is_some_and(|x| x.is_observer() && x.state == ClientState::NotReady)
    }));
    a.command("spectate");
    a.command("slot_bot Multi0 0 normal");
    assert!(a.pump(VERSION, |c| c.lobby.client_in_slot("Multi0").is_some()));
    a.command("state Ready");
    assert!(a.pump(VERSION, |c| c.got("StartGame")));
    assert!(b.pump(VERSION, |c| c.got("StartGame")));

    assert!(a.pump(VERSION, |c| c.frames.len() >= 6));
    let empty: Vec<(i32, i32)> = a.frames.iter().map(|f| (f.client, f.frame)).collect();
    assert_eq!(
        empty,
        [(a.index, 1), (a.index, 2), (a.index, 3), (b.index, 1), (b.index, 2), (b.index, 3)]
    );
    a.frames.clear();
    b.frames.clear();

    a.send_packet(1, &[]);
    assert!(a.pump(VERSION, |c| !c.frames.is_empty()));
    assert_eq!(a.frames[0].frame, 4);
    assert_eq!(a.frames[0].data, [order_type::ACK, 1]);
    assert!(b.pump(VERSION, |c| c.frames.iter().any(|f| f.frame == 4)));

    let (a_index, b_index) = (a.index, b.index);
    drop(a);
    assert!(b.pump(VERSION, |c| {
        c.frames
            .iter()
            .any(|f| f.frame == 5 && f.data.first() == Some(&order_type::DISCONNECT))
    }));
    let disconnect = b.frames.iter().find(|f| f.data.first() == Some(&order_type::DISCONNECT)).unwrap();
    assert_eq!(disconnect.client, 0);
    assert_eq!(disconnect.data[1..5], a_index.to_le_bytes());
    assert_ne!(a_index, b_index);
}

/// The next server batch among the datagrams of a WebTransport client for which `wanted` holds.
fn next_batch(datagrams: &Receiver<Vec<u8>>, wanted: impl Fn(&ServerBatch) -> bool) -> ServerBatch {
    let deadline = Instant::now() + READ_PATIENCE;
    loop {
        let data = datagrams
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("a server batch");
        if let ServerDatagram::Batch(batch) = ServerDatagram::decode(&data).expect("a valid server datagram")
            && wanted(&batch)
        {
            return batch;
        }
    }
}

fn empty_tick(frame: i32) -> Tick {
    Tick {
        frame,
        orders: Vec::new(),
        syncs: Vec::new(),
    }
}

/// A WebTransport client gets the pings as datagrams once its handshake is accepted, already in the lobby, and none on
/// the stream. A client that waits 1.5 s with its handshake gets no ping in that time. Its answers count for its
/// connection quality: answers with a timestamp 1000 ms in the past make it poor, and `SyncLatency` carries the latency
/// of at least 1000 ms once per second in the lobby.
#[test]
fn web_transport_pings_go_as_datagrams_in_the_lobby() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let a = join(server.port);
    let hash = a.request.clone().unwrap().web_transport_certificate_hash.unwrap();
    let (datagram_sender, datagrams) = channel();
    let session = webtransport::connect("127.0.0.1", server.port, Some(&hash), READ_PATIENCE, move |d| {
        let _ = datagram_sender.send(d);
    })
    .unwrap();
    let link = session.datagrams;
    let pings = Arc::new(AtomicUsize::new(0));
    let counted = pings.clone();
    std::thread::spawn(move || {
        while let Ok(data) = datagrams.recv() {
            let ServerDatagram::Ping { timestamp } = ServerDatagram::decode(&data).unwrap() else {
                panic!("only pings in the lobby");
            };
            counted.fetch_add(1, Ordering::Relaxed);
            let pong = ClientDatagram::Pong {
                timestamp: timestamp.saturating_sub(1000),
                queue_length: 0,
            };
            link.send(pong.encode());
        }
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(pings.load(Ordering::Relaxed), 0);
    let mut w = TestClient::from_stream(Box::new(session.stream));
    assert!(w.pump(VERSION, TestClient::joined));
    let poor = format!("ConnectionQuality@{}: Poor", w.index);
    assert!(w.pump(VERSION, |c| c.got(&poor)), "{:?}", w.messages);
    let index = w.index;
    let slow = |m: &String| {
        let latencies = rustora_net::extensions::parse_latencies(m);
        latencies.iter().any(|&(i, ms)| i == index && (1000..1100).contains(&ms))
    };
    assert!(w.pump(VERSION, |c| c.messages.iter().any(slow)), "{:?}", w.messages);
    let syncs = |c: &TestClient| {
        let latencies = c.messages.iter().map(|m| rustora_net::extensions::parse_latencies(m));
        latencies.filter(|l| !l.is_empty()).count()
    };
    let (first, since) = (syncs(&w), Instant::now());
    assert!(w.pump(VERSION, |c| syncs(c) >= first + 3));
    let elapsed = since.elapsed();
    assert!(
        (Duration::from_millis(1900)..Duration::from_millis(3300)).contains(&elapsed),
        "{elapsed:?}"
    );
    assert!(pings.load(Ordering::Relaxed) >= 3);
    assert_eq!(w.stream_pings, 0);
}

/// SIGTERM ends an independent server like the end of its game: the server closes its WebTransport sessions, so
/// their clients notice within moments instead of after the QUIC idle timeout of 30 s, and the process exits with 0
/// instead of starting a new Server object.
#[cfg(unix)]
#[test]
fn termination_signal_closes_web_transport_sessions() {
    let Some(engine) = engine_dir() else { return };
    let mut server = start_server(&engine, &[]);
    let a = join(server.port);
    let hash = a.request.clone().unwrap().web_transport_certificate_hash.unwrap();
    let session = webtransport::connect("127.0.0.1", server.port, Some(&hash), READ_PATIENCE, |_| {}).unwrap();
    let mut w = TestClient::from_stream(Box::new(session.stream));
    assert!(w.pump(VERSION, TestClient::joined));
    let pid = server.child.id().to_string();
    assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    let signalled = Instant::now();
    assert!(!w.pump(VERSION, |_| false));
    assert!(signalled.elapsed() < Duration::from_secs(5), "{:?}", signalled.elapsed());
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(signalled.elapsed() < READ_PATIENCE, "the server still runs");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
}

/// A WebTransport client in a game with a TCP client. The TCP handshake offers WebTransport and the session's own
/// handshake does not. The first batch switches the WebTransport client to datagrams after a marker on the stream.
/// Ticks and frames cross between the two transports and each arrives once, while batches get lost, repeated and
/// resent.
#[test]
fn web_transport_client_plays_with_a_tcp_client_over_datagrams() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let mut a = join(server.port);
    let offer = a.request.clone().unwrap();
    assert_eq!(offer.web_transport_port, server.port as i32);
    assert_eq!(offer.web_transport_protocol, compact::PROTOCOL_VERSION);
    let hash = offer.web_transport_certificate_hash.unwrap();
    let (datagram_sender, datagrams) = channel();
    let session = webtransport::connect("127.0.0.1", server.port, Some(&hash), READ_PATIENCE, move |d| {
        let _ = datagram_sender.send(d);
    })
    .unwrap();
    let link = session.datagrams;
    let mut w = TestClient::from_stream(Box::new(session.stream));
    assert!(w.pump(VERSION, TestClient::joined));
    assert_eq!(w.request.as_ref().unwrap().web_transport_port, 0);

    w.command("spectate");
    w.command("state NotReady");
    let (a_index, w_index) = (a.index, w.index);
    assert!(a.pump(VERSION, |c| {
        c.lobby
            .client_with_index(w_index)
            .is_some_and(|x| x.is_observer() && x.state == ClientState::NotReady)
    }));
    a.command("spectate");
    a.command("slot_bot Multi0 0 normal");
    assert!(a.pump(VERSION, |c| c.lobby.client_in_slot("Multi0").is_some()));
    a.command("state Ready");
    assert!(a.pump(VERSION, |c| c.got("StartGame") && c.frames.len() >= 6));
    assert!(w.pump(VERSION, |c| c.got("StartGame") && c.frames.len() >= 6));
    a.frames.clear();

    let send = |batch: &ClientBatch| assert!(link.send(batch.encode()));
    send(&ClientBatch {
        ack_seq: 0,
        first: true,
        ticks: vec![empty_tick(1)],
    });
    let marker = loop {
        let f = w.read_frame().expect("the marker");
        if let Some(batch) = compact::from_stream_packet(&f.data).filter(|_| f.frame == 0) {
            break ServerBatch::decode(batch).unwrap();
        }
    };
    assert!(marker.entries.is_empty());
    assert_eq!(next_batch(&datagrams, |b| b.ack_tick == 1).order_latency, 3);
    assert!(a.pump(VERSION, |c| c.frames.iter().any(|f| f.client == w_index && f.frame == 4)));

    let order = RawOrder {
        subject: Some(5),
        target: RawTarget::Cell {
            cell: CPos::new(3, 4),
            subcell: 0,
        },
        ..RawOrder::new("Move")
    };
    a.send_packet(1, &order.serialize());
    let entry = |b: &ServerBatch| b.entries.iter().find(|e| e.from == a_index && e.frame == 4).cloned();
    let first = entry(&next_batch(&datagrams, |b| entry(b).is_some())).unwrap();
    assert_eq!(first.payload, Payload::Orders(vec![order]));
    let resent = entry(&next_batch(&datagrams, |b| entry(b).is_some())).unwrap();
    assert_eq!(resent.seq, first.seq);

    let both = ClientBatch {
        ack_seq: first.seq,
        first: false,
        ticks: vec![empty_tick(2), empty_tick(3)],
    };
    send(&both);
    assert!(entry(&next_batch(&datagrams, |b| b.ack_tick == 3)).is_none());
    send(&ClientBatch {
        ticks: vec![empty_tick(2)],
        ..both.clone()
    });
    send(&both);
    send(&ClientBatch {
        ack_seq: first.seq,
        first: false,
        ticks: vec![empty_tick(4)],
    });
    assert!(a.pump(VERSION, |c| c.frames.iter().any(|f| f.client == w_index && f.frame == 7)));
    let frames: Vec<i32> = a.frames.iter().filter(|f| f.client == w_index).map(|f| f.frame).collect();
    assert_eq!(frames, [4, 5, 6, 7]);
}

/// Relays every session to the game server at `target`, without asking the master server.
struct TestRelay(String);

impl SessionHandler for TestRelay {
    fn session(&self, _id: u64, _session: webtransport::Session) {}
    fn datagram(&self, _id: u64, _data: Vec<u8>) {}
    fn open_relay(&self, _remote: std::net::SocketAddr, target: &str) -> Result<Box<dyn ByteStream>, RelayRefusal> {
        assert_eq!(target, self.0);
        let stream = TcpStream::connect(target).map_err(|_| RelayRefusal::Unreachable)?;
        stream.set_nodelay(true).unwrap();
        Ok(Box::new(stream))
    }
    fn relay(&self, session: RelaySession) {
        std::thread::spawn(move || rustora_server::relay::serve(session));
    }
}

/// A client on a relay session plays with a TCP client of a game server that the relay reaches over TCP, like an
/// OpenRA server. The relay turns the game server's pings into ping datagrams and the pongs into ping answers, acknowledges
/// a tick with the order latency of the game server's `Ack`, and carries ticks and frames as datagrams after the marker,
/// each once, while batches get repeated.
#[test]
fn a_relayed_client_plays_over_datagrams_with_a_tcp_client() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let mut a = join(server.port);
    let target = format!("127.0.0.1:{}", server.port);
    let relay = webtransport::ServerEndpoint::start(0, webtransport::Certificate::SelfSigned, Arc::new(TestRelay(target.clone()))).unwrap();
    let hash = relay.certificate_hash().unwrap();
    let (datagram_sender, datagrams) = channel();
    let session = webtransport::connect_relay(
        "127.0.0.1",
        relay.local_port().unwrap(),
        &target,
        Some(&hash),
        READ_PATIENCE,
        move |d| {
            let _ = datagram_sender.send(d);
        },
    )
    .unwrap();
    let link = session.datagrams;
    let mut w = TestClient::from_stream(Box::new(session.stream));
    assert!(w.pump(VERSION, TestClient::joined));
    let ping = loop {
        let data = datagrams.recv_timeout(READ_PATIENCE).expect("a ping datagram");
        if let Ok(ServerDatagram::Ping { timestamp }) = ServerDatagram::decode(&data) {
            break timestamp;
        }
    };
    link.send(
        ClientDatagram::Pong {
            timestamp: ping.saturating_sub(1000),
            queue_length: 0,
        }
        .encode(),
    );
    let (a_index, w_index) = (a.index, w.index);
    let slow = |m: &String| {
        let latencies = rustora_net::extensions::parse_latencies(m);
        latencies.iter().any(|&(i, ms)| i == w_index && ms >= 1000)
    };
    assert!(w.pump(VERSION, |c| c.messages.iter().any(slow)), "{:?}", w.messages);
    assert_eq!(w.stream_pings, 0);

    w.command("spectate");
    w.command("state NotReady");
    assert!(a.pump(VERSION, |c| {
        c.lobby
            .client_with_index(w_index)
            .is_some_and(|x| x.is_observer() && x.state == ClientState::NotReady)
    }));
    a.command("spectate");
    a.command("slot_bot Multi0 0 normal");
    assert!(a.pump(VERSION, |c| c.lobby.client_in_slot("Multi0").is_some()));
    a.command("state Ready");
    assert!(a.pump(VERSION, |c| c.got("StartGame") && c.frames.len() >= 6));
    assert!(w.pump(VERSION, |c| c.got("StartGame") && c.frames.len() >= 6));
    a.frames.clear();

    let send = |batch: &ClientBatch| assert!(link.send(batch.encode()));
    send(&ClientBatch {
        ack_seq: 0,
        first: true,
        ticks: vec![empty_tick(1)],
    });
    let marker = loop {
        let f = w.read_frame().expect("the marker");
        if let Some(batch) = compact::from_stream_packet(&f.data).filter(|_| f.frame == 0) {
            break ServerBatch::decode(batch).unwrap();
        }
    };
    assert!(marker.entries.is_empty());
    assert_eq!(next_batch(&datagrams, |b| b.ack_tick == 1).order_latency, 3);
    assert!(a.pump(VERSION, |c| c.frames.iter().any(|f| f.client == w_index && f.frame == 4)));

    let order = RawOrder {
        subject: Some(5),
        target: RawTarget::Cell {
            cell: CPos::new(3, 4),
            subcell: 0,
        },
        ..RawOrder::new("Move")
    };
    a.send_packet(1, &order.serialize());
    let entry = |b: &ServerBatch| b.entries.iter().find(|e| e.from == a_index && e.frame == 4).cloned();
    let first = entry(&next_batch(&datagrams, |b| entry(b).is_some())).unwrap();
    assert_eq!(first.payload, Payload::Orders(vec![order]));
    let resent = entry(&next_batch(&datagrams, |b| entry(b).is_some())).unwrap();
    assert_eq!(resent.seq, first.seq);

    let both = ClientBatch {
        ack_seq: first.seq,
        first: false,
        ticks: vec![empty_tick(2), empty_tick(3)],
    };
    send(&both);
    assert!(entry(&next_batch(&datagrams, |b| b.ack_tick == 3)).is_none());
    send(&ClientBatch {
        ticks: vec![empty_tick(2)],
        ..both.clone()
    });
    send(&both);
    send(&ClientBatch {
        ack_seq: first.seq,
        first: false,
        ticks: vec![empty_tick(4)],
    });
    assert!(a.pump(VERSION, |c| c.frames.iter().any(|f| f.client == w_index && f.frame == 7)));
    let frames: Vec<i32> = a.frames.iter().filter(|f| f.client == w_index).map(|f| f.frame).collect();
    assert_eq!(frames, [4, 5, 6, 7]);
    assert!(w.frames.iter().all(|f| f.data.first() != Some(&order_type::ACK)));
}

/// A WebTransport client in a game with two TCP clients gets a batch when all clients have sent their orders for a
/// frame, with the frames of both TCP clients, instead of a batch for each arriving frame. When one TCP client stops
/// sending, the frames of the other still arrive, after the coalescing time of two net frames (80 ms).
#[test]
fn web_transport_client_gets_a_batch_per_complete_frame() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let mut a = join(server.port);
    let mut b = join(server.port);
    let hash = a.request.clone().unwrap().web_transport_certificate_hash.unwrap();
    let (datagram_sender, datagrams) = channel();
    let session = webtransport::connect("127.0.0.1", server.port, Some(&hash), READ_PATIENCE, move |d| {
        let _ = datagram_sender.send(d);
    })
    .unwrap();
    let link = session.datagrams;
    let mut w = TestClient::from_stream(Box::new(session.stream));
    assert!(w.pump(VERSION, TestClient::joined));
    for c in [&mut w, &mut b] {
        c.command("spectate");
        c.command("state NotReady");
    }
    let (a_index, b_index, w_index) = (a.index, b.index, w.index);
    assert!(a.pump(VERSION, |c| {
        [b_index, w_index].iter().all(|&i| {
            c.lobby
                .client_with_index(i)
                .is_some_and(|x| x.is_observer() && x.state == ClientState::NotReady)
        })
    }));
    a.command("spectate");
    a.command("slot_bot Multi0 0 normal");
    assert!(a.pump(VERSION, |c| c.lobby.client_in_slot("Multi0").is_some()));
    a.command("state Ready");
    for c in [&mut a, &mut b, &mut w] {
        assert!(c.pump(VERSION, |c| c.got("StartGame") && c.frames.len() >= 9));
    }

    let send = |batch: ClientBatch| assert!(link.send(batch.encode()));
    send(ClientBatch {
        ack_seq: 0,
        first: true,
        ticks: vec![empty_tick(1)],
    });
    assert_eq!(next_batch(&datagrams, |batch| batch.ack_tick == 1).entries, []);
    let has = |batch: &ServerBatch, from: i32, frame: i32| batch.entries.iter().any(|e| e.from == from && e.frame == frame);
    let a_sent = Instant::now();
    a.send_packet(1, &[]);
    std::thread::sleep(Duration::from_millis(20));
    b.send_packet(1, &[]);
    let mut batch = next_batch(&datagrams, |batch| has(batch, a_index, 4));
    if !has(&batch, b_index, 4) {
        assert!(
            a_sent.elapsed() >= Duration::from_millis(60),
            "{batch:?} after {:?}",
            a_sent.elapsed()
        );
        batch = next_batch(&datagrams, |batch| has(batch, b_index, 4));
    }

    send(ClientBatch {
        ack_seq: batch.entries.last().unwrap().seq,
        first: false,
        ticks: Vec::new(),
    });
    std::thread::sleep(Duration::from_millis(50));
    let sent = Instant::now();
    a.send_packet(2, &[]);
    let batch = next_batch(&datagrams, |batch| has(batch, a_index, 5));
    assert!(!has(&batch, b_index, 5));
    assert!(sent.elapsed() >= Duration::from_millis(60), "{:?}", sent.elapsed());
}

/// The attack of 2026-11-28: a connection that skips the handshake, and then a validated client, send a malformed
/// order packet. The server drops both and forwards neither.
#[test]
fn malformed_orders_are_not_forwarded() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let port = server.port;
    let mut a = join(port);
    let garbage = vec![0xFF; 115];

    let mut attacker = TestClient::connect(port);
    let attacker_index = attacker.index;
    attacker.send_packet(1, &garbage);
    assert!(!attacker.pump(VERSION, |_| false), "the server kept the connection");

    let mut b = join(port);
    let b_index = b.index;
    assert!(a.pump(VERSION, |c| c.lobby.client_with_index(b_index).is_some()));
    b.send_packet(1, &garbage);
    assert!(!b.pump(VERSION, |_| false), "the server kept the client");
    assert!(a.pump(VERSION, |c| c.lobby.client_with_index(b_index).is_none()));
    let senders: Vec<i32> = a.frames.iter().map(|f| f.client).collect();
    assert!(
        !senders.contains(&attacker_index) && !senders.contains(&b_index),
        "forwarded: {senders:?}"
    );

    let log = server.support.join("rustora/Logs/malformed_packets.log");
    let deadline = Instant::now() + Duration::from_secs(10);
    let text = loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.lines().filter(|l| l.contains("kind=malformed")).count() >= 2 || Instant::now() > deadline {
            break text;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let dump = "ff".repeat(115);
    assert!(
        text.contains(&format!(
            "kind=malformed what=\"orders before the handshake\" client={attacker_index}"
        )),
        "{text}"
    );
    assert!(text.contains(&format!("client={b_index}")) && text.contains(&dump), "{text}");

    let captures = server.support.join("rustora/Logs/malformed_packets");
    let file = std::fs::read_dir(&captures)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains(&format!("-client{attacker_index}-")))
        .expect("a capture of the attacker");
    let mut expected = 119i32.to_le_bytes().to_vec();
    expected.extend_from_slice(&1i32.to_le_bytes());
    expected.extend_from_slice(&garbage);
    assert_eq!(std::fs::read(&file).unwrap(), expected);
    let name = file.file_name().unwrap().to_string_lossy().into_owned();
    assert!(text.contains(&format!("file={name}")), "{text}");
}

fn sync_packet(hash: i32) -> Vec<u8> {
    let mut p = vec![order_type::SYNC_HASH];
    p.extend_from_slice(&hash.to_le_bytes());
    p.extend_from_slice(&0u64.to_le_bytes());
    p
}

/// Joins a single player server through the in-memory pipe.
fn join_single_player(server: &SinglePlayerServer) -> TestClient {
    let mut c = TestClient::from_stream(Box::new(server.connector.connect().expect("the server runs")));
    assert!(c.pump(VERSION, TestClient::joined), "client was not accepted");
    c
}

/// Connects to a single player server with `name` and applies server orders until `done` holds.
fn connect_single_player_as(server: &SinglePlayerServer, name: &str, done: fn(&TestClient) -> bool) -> (TestClient, bool) {
    let mut c = TestClient::from_stream(Box::new(server.connector.connect().expect("the server runs")));
    c.name = Some(name.to_string());
    let reached = c.pump(VERSION, done);
    (c, reached)
}

#[test]
fn kick_with_name_ban_rejects_the_name() {
    let Some(engine) = engine_dir() else { return };
    let support = std::env::temp_dir().join(format!("rustora-name-ban-test-{}", std::process::id()));
    let server = single_player_server(&engine, &support, InitialLobby::Plain);
    let mut admin = join_single_player(&server);
    let (mut troll, joined) = connect_single_player_as(&server, "Troll", TestClient::joined);
    assert!(joined);
    let troll_index = troll.index;
    admin.command(&format!("kick {troll_index} False True"));
    assert!(!troll.pump(VERSION, |_| false));
    assert!(troll.got("notification-you-were-kicked"), "{:?}", troll.messages);

    let (again, joined) = connect_single_player_as(&server, "Troll", TestClient::joined);
    assert!(!joined);
    assert!(again.got("notification-you-were-temp-banned"), "{:?}", again.messages);
    let (_other, joined) = connect_single_player_as(&server, "Other", TestClient::joined);
    assert!(joined);
    let (_other_case, joined) = connect_single_player_as(&server, "troll", TestClient::joined);
    assert!(joined, "name bans compare the exact name");

    let (mut kicked, joined) = connect_single_player_as(&server, "Kicked", TestClient::joined);
    assert!(joined);
    admin.command(&format!("kick {} True", kicked.index));
    assert!(!kicked.pump(VERSION, |_| false));
    let (_kicked, joined) = connect_single_player_as(&server, "Kicked", TestClient::joined);
    assert!(joined, "a temporary ban without the name ban bans only the address");
}

/// Connects to the server at `port` with `name` and applies server orders until the client joined or was dropped.
fn join_as(port: u16, name: &str) -> (TestClient, bool) {
    let mut c = TestClient::connect(port);
    c.name = Some(name.to_string());
    let joined = c.pump(VERSION, TestClient::joined);
    (c, joined)
}

#[test]
fn auto_ban_ips_by_nickname_bans_the_address_of_a_later_join_with_the_name() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &[]);
    let port = server.port;
    let mut admin = join(port);
    let (mut troll, joined) = join_as(port, "Troll");
    assert!(joined);
    admin.command(&format!("kick {} False True", troll.index));
    assert!(!troll.pump(VERSION, |_| false));
    let (_, joined) = join_as(port, "Other");
    assert!(joined, "without auto_ban_ips_by_nickname the name ban leaves the address alone");

    let (mut pest, joined) = join_as(port, "Pest");
    assert!(joined);
    admin.command(&format!("kick {} False True True", pest.index));
    assert!(!pest.pump(VERSION, |_| false));
    let (_, joined) = join_as(port, "Another");
    assert!(joined, "the kick itself does not ban the address");
    let (again, joined) = join_as(port, "Pest");
    assert!(!joined);
    assert!(again.got("notification-you-were-temp-banned"), "{:?}", again.messages);
    let (renamed, joined) = join_as(port, "Renamed");
    assert!(!joined, "the join with the banned name banned the address");
    assert!(renamed.got("notification-you-were-temp-banned"), "{:?}", renamed.messages);
}

#[test]
fn ban_unban_and_banlist_commands() {
    let Some(engine) = engine_dir() else { return };
    let support = std::env::temp_dir().join(format!("rustora-ban-command-test-{}", std::process::id()));
    let server = single_player_server(&engine, &support, InitialLobby::Plain);
    let mut admin = join_single_player(&server);
    let (mut troll, joined) = connect_single_player_as(&server, "Troll", TestClient::joined);
    assert!(joined);

    troll.command("ban Admin");
    assert!(troll.pump(VERSION, |c| c.got("notification-admin-ban")));
    admin.command("ban Troll");
    assert!(!troll.pump(VERSION, |_| false));
    assert!(troll.got("notification-you-were-temp-banned"), "{:?}", troll.messages);
    assert!(
        admin.pump(VERSION, |c| c.got_with("notification-ban-added", "Troll")),
        "{:?}",
        admin.messages
    );
    let (_, joined) = connect_single_player_as(&server, "Troll", TestClient::joined);
    assert!(!joined);

    admin.command("ban 10.1.2.3");
    admin.command("banlist");
    assert!(
        admin.pump(VERSION, |c| c.got_with("notification-ban-list-nicknames", "Troll")),
        "{:?}",
        admin.messages
    );
    assert!(
        admin.got_with("notification-ban-list-addresses", "10.1.2.3"),
        "{:?}",
        admin.messages
    );

    admin.command("unban Troll");
    admin.command("unban 10.1.2.3");
    admin.command("unban nobody");
    assert!(
        admin.pump(VERSION, |c| c.got_with("notification-ban-unknown", "nobody")),
        "{:?}",
        admin.messages
    );
    assert!(admin.got_with("notification-ban-removed", "Troll") && admin.got_with("notification-ban-removed", "10.1.2.3"));
    let (_troll, joined) = connect_single_player_as(&server, "Troll", TestClient::joined);
    assert!(joined);
    admin.command("banlist");
    assert!(
        admin.pump(VERSION, |c| c.got("notification-ban-list-empty")),
        "{:?}",
        admin.messages
    );
}

#[test]
fn idle_lobby_clients_are_warned_and_dropped() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &["--idle-timeout", "4"]);
    let port = server.port;
    let mut idle = join(port);
    let mut active = join(port);
    let start = Instant::now();
    assert!(idle.pump(VERSION, |c| c.got("notification-idle-warning")), "{:?}", idle.messages);
    assert!(start.elapsed() < Duration::from_secs(4));
    while start.elapsed() < Duration::from_secs(6) {
        active.command("state NotReady");
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(!idle.pump(VERSION, |_| false));
    assert!(idle.got("notification-you-were-dropped-idle"), "{:?}", idle.messages);
    let idle_index = idle.index;
    assert!(active.pump(VERSION, |c| c.lobby.client_with_index(idle_index).is_none()));
    assert!(active.joined());
}

#[test]
fn single_player_server_saves_a_game_and_loads_it_again() {
    let Some(engine) = engine_dir() else { return };
    let support = std::env::temp_dir().join(format!("rustora-save-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&support);

    let server_a = single_player_server(&engine, &support, InitialLobby::Plain);
    let mut a = join_single_player(&server_a);
    a.command("spectate");
    a.command("slot_bot Multi0 0 normal");
    assert!(a.pump(VERSION, |c| c.lobby.client_in_slot("Multi0").is_some()));
    a.command("state Ready");
    assert!(a.pump(VERSION, |c| c.got("StartGame") && !c.frames.is_empty()));
    assert!(a.lobby.global_settings.enable_singleplayer);
    a.send_packet(1, &[]);
    a.send_packet(1, &sync_packet(1234));
    a.send_packet(2, &[]);
    assert!(a.pump(VERSION, |c| c.frames.iter().any(|f| f.frame == 3)));
    let trait_data = RawOrder::from_target_string("GameSaveTraitData", "3:\n\tKey: value", true);
    a.send_packet(0, &trait_data.serialize());
    let create = RawOrder::from_target_string("CreateGameSave", "../test.orasav", true);
    a.send_packet(0, &create.serialize());
    assert!(a.pump(VERSION, |c| c.got("..test.orasav")));
    let file = rustora_core::own_files::saves_dir(&support, "ra", VERSION).join("..test.orasav");
    assert!(file.exists());
    drop(a);

    let server_b = single_player_server(&engine, &support, InitialLobby::Plain);
    let mut b = join_single_player(&server_b);
    let load = RawOrder::from_target_string("LoadGameSave", "..test.orasav", true);
    b.send_packet(0, &load.serialize());
    assert!(b.pump(VERSION, |c| {
        c.lobby.client_in_slot("Multi0").is_some_and(|x| x.bot.as_deref() == Some("normal"))
    }));
    b.command("state Ready");
    assert!(b.pump(VERSION, |c| c.got("SaveLastOrdersFrame") && c.frames.iter().any(|f| f.frame == 4)));
    assert!(b.got("SaveSyncFrame: 1"));
    assert!(b.got("Key: value"));
    let frames: Vec<i32> = b.frames.iter().filter(|f| f.data.is_empty()).map(|f| f.frame).collect();
    assert_eq!(frames, [1, 2, 3, 4]);
    assert_eq!(
        b.frames.iter().find(|f| f.frame == 1 && !f.data.is_empty()).unwrap().data,
        sync_packet(1234)
    );
    drop(b);

    let independent = start_server(&engine, &["--support-dir", support.to_str().unwrap()]);
    let mut c = join(independent.port);
    c.send_packet(0, &load.serialize());
    c.command("spectate");
    let index = c.index;
    assert!(c.pump(VERSION, |x| x.lobby.client_with_index(index).is_some_and(Client::is_observer)));
    assert!(c.lobby.clients.iter().all(|x| !x.is_bot()));
}

#[test]
fn valid_signature_sets_the_fingerprint() {
    let Some(engine) = engine_dir() else { return };
    let ((fingerprint, key), yaml) = identity();
    let (url, requests) = start_http_stub(yaml);
    let server = start_server(&engine, &["--player-profile-url", &url, "--require-authentication"]);
    let port = server.port;
    let mut c = TestClient::connect(port);
    c.identity = Some((fingerprint.clone(), key));
    assert!(c.pump(VERSION, TestClient::joined));
    assert_eq!(c.lobby.client_with_index(c.index).unwrap().fingerprint.as_ref(), Some(&fingerprint));
    assert!(requests.recv().unwrap().0.starts_with(&format!("GET /{fingerprint} ")));
}

#[test]
fn bad_signature_counts_as_not_authenticated() {
    let Some(engine) = engine_dir() else { return };
    let ((fingerprint, _), yaml) = identity();
    let ((_, other_key), _) = identity();
    let (url, _requests) = start_http_stub(yaml);
    let server = start_server(&engine, &["--player-profile-url", &url, "--require-authentication"]);
    let port = server.port;
    let mut c = TestClient::connect(port);
    c.identity = Some((fingerprint.clone(), other_key.clone()));
    assert!(!c.pump(VERSION, TestClient::joined));
    assert!(c.got("notification-requires-authentication"), "{:?}", c.messages);

    let server = start_server(&engine, &["--player-profile-url", &url]);
    let port = server.port;
    let mut c = TestClient::connect(port);
    c.identity = Some((fingerprint, other_key));
    assert!(c.pump(VERSION, TestClient::joined));
    assert_eq!(c.lobby.client_with_index(c.index).unwrap().fingerprint, None);
}

#[test]
fn unsigned_client_and_blacklisted_profile_are_rejected() {
    let Some(engine) = engine_dir() else { return };
    let server = start_server(&engine, &["--require-authentication"]);
    let port = server.port;
    let mut c = TestClient::connect(port);
    assert!(!c.pump(VERSION, TestClient::joined));
    assert!(c.got("notification-requires-authentication"), "{:?}", c.messages);

    let (identity, yaml) = identity();
    let (url, _requests) = start_http_stub(yaml);
    let server = start_server(&engine, &["--player-profile-url", &url, "--profile-blacklist", "42"]);
    let port = server.port;
    let mut c = TestClient::connect(port);
    c.identity = Some(identity);
    assert!(!c.pump(VERSION, TestClient::joined));
    assert!(c.got("notification-no-permission-to-join"), "{:?}", c.messages);
}

#[test]
fn advertising_posts_the_game_and_its_changes() {
    let Some(engine) = engine_dir() else { return };
    let (url, requests) = start_http_stub(String::new());
    let server = start_server(
        &engine,
        &[
            "--advertise-online",
            "--disable-irc-advertisement",
            "--server-advertise-url",
            &url,
            "--name",
            "Stub Game",
        ],
    );
    let port = server.port;
    let timeout = Duration::from_secs(60);
    let (first, body) = requests.recv_timeout(timeout).unwrap();
    assert!(first.starts_with("POST "), "{first}");
    assert!(body.starts_with("Game:\n\tProtocol: 2\n\tName: Stub Game\n"), "{body}");
    assert!(body.contains("\tState: 1\n"), "{body}");
    assert!(body.contains(&format!("\tAddress: 0.0.0.0:{port}\n")), "{body}");
    let mut c = join(port);
    let deadline = Instant::now() + timeout;
    let name = format!("Player{}", c.index);
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        let (_, body) = requests.recv_timeout(wait).expect("no update with the client");
        if body.contains(&name) {
            break;
        }
        c.command("spectate");
    }
}

#[test]
fn the_dummy_player_greets_the_first_human_and_returns_to_an_empty_lobby() {
    let Some(engine) = engine_dir() else { return };
    let (url, requests) = start_http_stub(String::new());
    let server = start_server(
        &engine,
        &[
            "--advertise-online",
            "--disable-irc-advertisement",
            "--server-advertise-url",
            &url,
            "--dummy-player",
        ],
    );
    let timeout = Duration::from_secs(60);
    let (_, body) = requests.recv_timeout(timeout).unwrap();
    assert!(body.contains("\tName: Dummy\n"), "{body}");
    let mut c = TestClient::connect(server.port);
    let mut saw_dummy = false;
    assert!(c.pump(VERSION, |c| {
        saw_dummy |= c.lobby.clients.iter().any(|x| x.name.as_deref() == Some("Dummy"));
        c.got("hf!") && c.got_with("notification-lobby-disconnected", "Dummy")
    }));
    assert!(saw_dummy);
    assert!(c.pump(VERSION, |c| c.joined()
        && c.lobby.clients.iter().all(|x| x.name.as_deref() != Some("Dummy"))));
    let name = format!("Player{}", c.index);
    let deadline = Instant::now() + timeout;
    loop {
        let (_, body) = requests.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        if body.contains(&name) {
            assert!(!body.contains("Dummy"), "{body}");
            break;
        }
    }
    drop(c);
    loop {
        let (_, body) = requests.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        if !body.contains(&name) {
            assert!(body.contains("\tName: Dummy\n"), "{body}");
            break;
        }
    }
}

#[test]
fn servers_are_silent_towards_the_master_server_by_default() {
    let Some(engine) = engine_dir() else { return };
    let (url, requests) = start_http_stub(String::new());
    let server = start_server(&engine, &["--server-advertise-url", &url]);
    let c = join(server.port);
    assert!(c.joined());
    assert!(requests.recv_timeout(Duration::from_secs(3)).is_err());
}

#[test]
fn a_dependent_server_ends_with_its_client_process() {
    let Some(engine) = engine_dir() else { return };
    let mut server = start_server(&engine, &["--dependent"]);
    assert!(join(server.port).joined());
    drop(server.child.stdin.take());
    let start = Instant::now();
    while server.child.try_wait().unwrap().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the server still runs without its client"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn servers_write_their_log_channels() {
    let Some(engine) = engine_dir() else { return };
    let independent = start_server(&engine, &[]);
    let dependent = start_server(&engine, &["--dependent"]);
    for (server, file) in [(&independent, "independent-server.log"), (&dependent, "server.log")] {
        let log = rustora_core::own_files::logs_dir(&server.support).join(file);
        let start = Instant::now();
        while !std::fs::read_to_string(&log).is_ok_and(|t| t.contains("Initial map")) {
            assert!(start.elapsed() < Duration::from_secs(15), "{} lacks the initial map", log.display());
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[test]
fn skirmish_without_setup_gets_a_bot() {
    let Some(engine) = engine_dir() else { return };
    let support = std::env::temp_dir().join(format!("rustora-skirmish-test-{}", std::process::id()));
    let server = single_player_server(&engine, &support, InitialLobby::Skirmish(None));
    let mut c = join_single_player(&server);
    assert!(c.pump(VERSION, |c| c.lobby.clients.iter().any(Client::is_bot)));
    assert!(!support.join("skirmish.ra.yaml").exists(), "the server writes no skirmish file");
    assert_eq!(server.support, support);
}

#[test]
fn skirmish_setup_is_applied_when_the_host_joins() {
    let Some(engine) = engine_dir() else { return };
    let support = std::env::temp_dir().join(format!("rustora-setup-test-{}", std::process::id()));
    let slot = |slot: &str, team: i32| SlotSetup {
        slot: Some(slot.to_string()),
        faction: Some("england".to_string()),
        team,
        ..Default::default()
    };
    let setup = LobbySetup {
        map: test_map_uid(&engine),
        options: vec![("startingcash".to_string(), "10000".to_string())],
        player: Some(slot("Multi1", 2)),
        bots: vec![BotSetup {
            bot_type: "normal".to_string(),
            slot: slot("Multi0", 1),
        }],
    };
    let server = single_player_server(&engine, &support, InitialLobby::Skirmish(Some(setup)));
    let mut c = join_single_player(&server);
    let index = c.index;
    assert!(c.pump(VERSION, |c| c.lobby.client_in_slot("Multi0").is_some()));
    let host = c.lobby.client_with_index(index).unwrap();
    assert_eq!((host.slot.as_deref(), host.team), (Some("Multi1"), 2));
    let bot = c.lobby.client_in_slot("Multi0").unwrap();
    assert_eq!(
        (bot.bot.as_deref(), bot.team, bot.faction.as_deref()),
        (Some("normal"), 1, Some("england"))
    );
    let cash = c
        .lobby
        .global_settings
        .lobby_options
        .get("startingcash")
        .and_then(|o| o.value.clone());
    assert_eq!(cash.as_deref(), Some("10000"));
}

/// The map package `source` with the title `title`, which gives it a new uid, and that uid.
fn retitled_map(source: &Path, title: &str) -> (Vec<u8>, String) {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(source).unwrap()).unwrap();
    let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).unwrap();
        let name = file.name().unwrap().to_string();
        let mut data = Vec::new();
        file.read_to_end(&mut data).unwrap();
        if name == "map.yaml" {
            let text = String::from_utf8(data).unwrap();
            let lines: Vec<String> = text
                .lines()
                .map(|l| {
                    if l.starts_with("Title:") {
                        format!("Title: {title}")
                    } else {
                        l.to_string()
                    }
                })
                .collect();
            data = (lines.join("\n") + "\n").into_bytes();
        }
        out.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        out.write_all(&data).unwrap();
    }
    let data = out.finish().unwrap().into_inner();
    let package = rustora_fs::ZipPackage::from_bytes(data.clone(), "retitled.oramap").unwrap();
    let uid = rustora_game::map::MapPackage::load(Arc::new(package)).unwrap().uid;
    (data, uid)
}

/// A server without a map pool lists its maps for rustora clients only, again after it downloaded one.
#[test]
fn rustora_clients_get_the_maps_of_a_server_without_a_map_pool() {
    let Some(engine) = engine_dir() else { return };
    let (package, uid) = retitled_map(&engine.join("mods/ra/maps").join(MAP), "Offered Lord");
    let (url, _requests) = start_http_stub(package);
    let server = start_server(&engine, &["--map-repository", &url]);
    let mut admin = join(server.port);
    let initial = admin.lobby.global_settings.map.clone().unwrap();
    let mut openra = join(server.port);

    let software = RawOrder::from_target_string(extensions::CLIENT_SOFTWARE, &extensions::own_software(), true);
    admin.send_packet(0, &software.serialize());
    let is_list = |m: &String, uid: &str| m.split(", ").count() > 1 && m.split(", ").any(|u| u == uid);
    assert!(admin.pump(VERSION, |c| c.messages.iter().any(|m| is_list(m, &initial))));
    assert!(!admin.messages.iter().any(|m| is_list(m, &uid)));

    admin.command(&format!("map {uid}"));
    assert!(admin.pump(VERSION, |c| c.messages.iter().any(|m| is_list(m, &uid))));
    assert!(openra.pump(VERSION, |c| c.lobby.global_settings.map.as_deref() == Some(uid.as_str())));
    assert!(!openra.messages.iter().any(|m| is_list(m, &initial)));
}

#[test]
fn admin_chooses_a_map_that_the_server_downloads_from_the_map_repository() {
    let Some(engine) = engine_dir() else { return };
    let (package, uid) = retitled_map(&engine.join("mods/ra/maps").join(MAP), "Downloaded Lord");
    let (url, requests) = start_http_stub(package);
    let server = start_server(&engine, &["--map-repository", &url]);
    let mut admin = join(server.port);

    admin.command(&format!("map {uid}"));
    assert!(
        admin.pump(VERSION, |c| c.lobby.global_settings.map.as_deref() == Some(uid.as_str())),
        "{:?}",
        admin.messages
    );
    assert!(admin.got("notification-searching-map"));
    assert!(requests.recv().unwrap().0.starts_with(&format!("GET /{uid} ")));
    let folder = server.support.join("maps/ra/release-20250330");
    assert!(folder.join(format!("{uid}.oramap")).is_file());

    let wrong = "0".repeat(40);
    admin.command(&format!("map {wrong}"));
    assert!(admin.pump(VERSION, |c| c.got("notification-unknown-map")));
    assert_eq!(admin.lobby.global_settings.map.as_deref(), Some(uid.as_str()));
    assert!(!folder.join(format!("{wrong}.oramap")).exists());
}
