// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The game server (`OpenRA.Game/Server/Server.cs`) with the `PlayerPinger` trait.
//! Not ported yet: replay recording, which C# independent (dedicated) servers do not enable by default.

use rustora_core::hash::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use rustora_core::fieldloader::Color;
use rustora_core::hash::{IndexMap, IndexSet};
use rustora_core::miniyaml::{MiniYaml, MiniYamlNode, nodes_to_string};
use rustora_core::world_types::MersenneTwister;
use rustora_game::players::{make_slot, sync_client_to_player_reference};
use rustora_net::binary::Reader;
use rustora_net::extensions;
use rustora_net::game_save::{GameSave, sanitized_file_name, saves_dir};
use rustora_net::handshake::{HANDSHAKE_PROTOCOL, HandshakeRequest, HandshakeResponse, ORDERS_PROTOCOL};
use rustora_net::lobby_setup::InitialLobby;
use rustora_net::order::{Packet, RawOrder, SYNC_HASH_ORDER_LENGTH, order_type};
use rustora_net::session::{Client, ClientState, ConnectionQuality, Global, Session};
use rustora_net::stream::{ByteStream, PipeEnd, pipe};
use rustora_net::webtransport::{self, ServerEndpoint, SessionHandler};

use crate::asset_proxy::AssetProxy;
use crate::auth::{PlayerProfile, check_profile};
use crate::connection::{ClientOrigin, Connection, Event, run_time};
use crate::datagrams::DatagramState;
use crate::forensics::{Forensics, MAX_CAPTURE_BYTES, frame_bytes, log_malformed, save_capture};
use crate::map_files;
use crate::master_server::MasterServerPinger;
use crate::mod_info::{MAP_STATUS_UNSAFE_CUSTOM_RULES, MapInfo, ServerMod};
use crate::nat::PortForward;
use crate::order_buffer::OrderBuffer;
use crate::relay::Relay;
use crate::vote_kick::VoteKickTracker;
use rustora_net::geoip::{self, GeoIp};

const PING_INTERVAL: u64 = 5000;
const CONN_REPORT_INTERVAL: u64 = 20000;
const CONN_TIMEOUT: u64 = 60000;
const DEFAULT_PLAYER_NAME: &str = "Commander";
const LOCAL_GAME_NAME: &str = "Skirmish Game";
const DEFAULT_MOTD: &str = "Welcome, have fun and good luck!";
/// The most events the server handles in a row before it runs its periodic work and sends due datagrams.
const EVENT_BATCH: usize = 64;
/// How many net frames the batch of a WebTransport client waits at most for the orders of all clients.
const COALESCING_FRAMES: u32 = 2;
pub const WHITE: Color = Color::from_argb(255, 255, 255, 255);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerState {
    WaitingPlayers,
    GameStarted,
    ShuttingDown,
}

/// `ServerType`, by who hosts the server and who can join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerType {
    /// A server inside a client process for a game of that client alone: skirmish, mission, loaded save or restart
    /// (`Local` and `Skirmish` in C#). It opens no port, and the client connects through an in-memory pipe.
    SinglePlayer,
    /// A server process that a client starts for a game that others join. It ends with that client.
    Multiplayer,
    /// A server process that runs on its own and starts a new Server object after each game (`Dedicated` in C#).
    Independent,
}

/// The `ServerSettings` the server uses.
#[derive(Clone, Debug)]
pub struct ServerSettings {
    pub server_type: ServerType,
    pub name: String,
    pub listen_port: u16,
    pub map: Option<String>,
    pub password: String,
    pub enable_singleplayer: bool,
    pub enable_sync_reports: bool,
    pub share_anonymized_ips: bool,
    /// `EnableGeoIP`: looks up the country of each multiplayer client.
    pub enable_geoip: bool,
    pub ban: Vec<String>,
    pub map_pool: Vec<String>,
    pub seed: Option<i32>,
    pub support_dir: PathBuf,
    pub flood_limit_join_cooldown: u64,
    pub flood_limit_interval: u64,
    pub flood_limit_message_count: usize,
    pub flood_limit_cooldown: u64,
    pub enable_vote_kick: bool,
    pub vote_kick_timer: u64,
    pub vote_kicker_cooldown: u64,
    pub advertise_online: bool,
    pub server_advertise_url: String,
    pub require_authentication: bool,
    pub profile_id_whitelist: Vec<i32>,
    pub profile_id_blacklist: Vec<i32>,
    pub player_profile_url: String,
    pub discover_nat_devices: bool,
    pub nat_port_mapping_lifetime: u32,
    /// What the server does to the lobby when the host joins.
    pub initial_lobby: InitialLobby,
    /// rustora: the milliseconds after which a multiplayer server drops a client that sent no order in the lobby.
    /// The client gets a warning a minute before, or halfway for timeouts below two minutes. 0 disables it.
    pub idle_timeout: u64,
    /// rustora: a multiplayer server also accepts WebTransport clients on the UDP port with the number of its TCP port.
    pub enable_web_transport: bool,
    /// rustora: PEM files of the WebTransport certificate chain and its key, which a certificate authority signed.
    /// Without them the server uses a self-signed certificate that clients pin by its hash.
    pub web_transport_certificate: Option<(PathBuf, PathBuf)>,
    /// rustora: WebTransport sessions on `/assets` download the files of the asset proxy's whitelist for web clients.
    pub asset_proxy: bool,
    /// rustora: WebTransport sessions on `/relay/<ip>:<port>` connect web clients to the game servers of the master
    /// server's list, see `relay`.
    pub relay: bool,
    /// rustora: a lobby without human players shows the virtual player Dummy to the master server, see `dummy`.
    pub dummy_player: bool,
}

impl Default for ServerSettings {
    fn default() -> Self {
        ServerSettings {
            server_type: ServerType::Independent,
            name: String::new(),
            listen_port: 1234,
            map: None,
            password: String::new(),
            enable_singleplayer: false,
            enable_sync_reports: false,
            share_anonymized_ips: true,
            enable_geoip: true,
            ban: Vec::new(),
            map_pool: Vec::new(),
            seed: None,
            support_dir: PathBuf::new(),
            flood_limit_join_cooldown: 5000,
            flood_limit_interval: 5000,
            flood_limit_message_count: 5,
            flood_limit_cooldown: 15000,
            enable_vote_kick: true,
            vote_kick_timer: 30000,
            vote_kicker_cooldown: 120000,
            advertise_online: false,
            server_advertise_url: rustora_net::web::SERVER_ADVERTISE_URL.to_string(),
            require_authentication: false,
            profile_id_whitelist: Vec::new(),
            profile_id_blacklist: Vec::new(),
            player_profile_url: rustora_net::web::PLAYER_PROFILE_URL.to_string(),
            discover_nat_devices: false,
            nat_port_mapping_lifetime: 36000,
            initial_lobby: InitialLobby::Plain,
            idle_timeout: 30 * 60 * 1000,
            enable_web_transport: true,
            web_transport_certificate: None,
            asset_proxy: false,
            relay: false,
            dummy_player: false,
        }
    }
}

/// An argument of a fluent message, the `FluentArgument` types.
#[derive(Clone, Debug)]
pub enum FluentArg {
    Text(String),
    Number(i64),
}

impl From<&str> for FluentArg {
    fn from(v: &str) -> Self {
        FluentArg::Text(v.to_string())
    }
}

impl From<&String> for FluentArg {
    fn from(v: &String) -> Self {
        FluentArg::Text(v.clone())
    }
}

impl From<i64> for FluentArg {
    fn from(v: i64) -> Self {
        FluentArg::Number(v)
    }
}

impl std::fmt::Display for FluentArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FluentArg::Text(t) => f.write_str(t),
            FluentArg::Number(n) => write!(f, "{n}"),
        }
    }
}

/// The text of a Fluent message for the console and the log: `template` with each placeholder `{ $name }` replaced by
/// its argument. A message that the server has no simple text for, such as one with a selector, is written as its
/// key followed by the arguments.
fn format_fluent_message(template: &str, key: &str, args: &[(&str, FluentArg)]) -> String {
    if template == key {
        let mut line = key.to_string();
        for (name, value) in args {
            line.push_str(&format!(" {name}={value}"));
        }
        return line;
    }
    let mut line = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let Some(len) = rest[start..].find('}') else {
            break;
        };
        let placeholder = &rest[start..start + len + 1];
        let name = placeholder[1..len].trim().strip_prefix('$');
        line.push_str(&rest[..start]);
        match args.iter().find(|(n, _)| Some(*n) == name) {
            Some((_, value)) => line.push_str(&value.to_string()),
            None => line.push_str(placeholder),
        }
        rest = &rest[start + len + 1..];
    }
    line.push_str(rest);
    line
}

/// `FluentMessage.Serialize`.
pub fn serialize_fluent_message(key: &str, args: &[(&str, FluentArg)]) -> String {
    let mut root = vec![
        MiniYamlNode::with_value_str("Protocol", "1"),
        MiniYamlNode::with_value_str("Key", key),
    ];
    if !args.is_empty() {
        let nodes = args
            .iter()
            .enumerate()
            .map(|(i, (k, v))| {
                let (value, ty) = match v {
                    FluentArg::Text(t) => (t.clone(), "String"),
                    FluentArg::Number(n) => (n.to_string(), "Number"),
                };
                let fields = vec![
                    MiniYamlNode::with_value_str("Key", *k),
                    MiniYamlNode::with_value_str("Value", value),
                    MiniYamlNode::with_value_str("Type", ty),
                ];
                MiniYamlNode::new(format!("Argument@{i}"), MiniYaml::new(None, fields))
            })
            .collect();
        root.push(MiniYamlNode::new("Arguments", MiniYaml::new(None, nodes)));
    }
    let mut lines = Vec::new();
    MiniYaml::new(None, root).to_lines("FluentMessage", None, &mut lines);
    lines.join("\n")
}

fn sanitized_name(dirty: &str) -> String {
    dirty.chars().filter(|c| !"#@:\n\t[]{}<>\"`".contains(*c)).collect()
}

/// `Settings.SanitizedPlayerName`.
pub fn sanitized_player_name(dirty: &str) -> String {
    let clean = sanitized_name(dirty);
    let clean = if clean.trim().is_empty() || clean == "Open" || clean == "Closed" {
        DEFAULT_PLAYER_NAME.to_string()
    } else {
        clean
    };
    clean.chars().take(16).collect()
}

/// `Session.AnonymizeIP`: IPv4 addresses without the last octet, nothing for IPv6.
fn anonymize_ip(ip: IpAddr) -> Option<String> {
    let v4 = match ip {
        IpAddr::V4(v) => Some(v),
        IpAddr::V6(v) => v.to_ipv4_mapped(),
    }?;
    let o = v4.octets();
    Some(format!("{}.{}.{}.*", o[0], o[1], o[2]))
}

pub(crate) fn create_frame(client: i32, frame: i32, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(data.len() + 12);
    v.extend_from_slice(&(data.len() as i32 + 4).to_le_bytes());
    v.extend_from_slice(&client.to_le_bytes());
    v.extend_from_slice(&frame.to_le_bytes());
    v.extend_from_slice(data);
    v
}

/// The sender, frame number and data of a frame that [`create_frame`] made.
fn split_frame(frame: &[u8]) -> Option<(i32, i32, &[u8])> {
    let from = i32::from_le_bytes(frame.get(4..8)?.try_into().ok()?);
    let number = i32::from_le_bytes(frame.get(8..12)?.try_into().ok()?);
    Some((from, number, &frame[12..]))
}

fn create_ack_frame(frame: i32, count: u8) -> Vec<u8> {
    create_frame(0, frame, &[order_type::ACK, count])
}

fn create_tick_scale_frame(scale: f32) -> Vec<u8> {
    let mut data = vec![order_type::TICK_SCALE];
    data.extend_from_slice(&scale.to_le_bytes());
    create_frame(0, 0, &data)
}

fn random_guid(random: &mut MersenneTwister) -> String {
    let b: Vec<u8> = (0..16).map(|_| random.next() as u8).collect();
    let hex = |r: std::ops::Range<usize>| b[r].iter().map(|x| format!("{x:02x}")).collect::<String>();
    format!("{}-{}-{}-{}-{}", hex(0..4), hex(4..6), hex(6..8), hex(8..10), hex(10..16))
}

fn open_listener(address: SocketAddr) -> std::io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&address.into())?;
    socket.listen(128)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Opens a listener on `port` for each of `addresses`. Port 0 lets the system choose a free port for the first
/// address; the others use the same port, and a conflict there starts over with a new port. Returns the listeners and
/// their port.
fn open_listeners(addresses: &[IpAddr], port: u16, last_error: &mut Option<std::io::Error>) -> (Vec<TcpListener>, u16) {
    const ATTEMPTS_FOR_A_FREE_PORT: usize = 16;
    let attempts = if port == 0 { ATTEMPTS_FOR_A_FREE_PORT } else { 1 };
    let mut result = (Vec::new(), port);
    for _ in 0..attempts {
        let mut listeners = Vec::new();
        let mut chosen = port;
        let mut conflict = false;
        for &ip in addresses {
            let address = SocketAddr::new(ip, chosen);
            match open_listener(address) {
                Ok(l) => {
                    if chosen == 0 {
                        chosen = l.local_addr().map_or(0, |a| a.port());
                    }
                    listeners.push(l);
                }
                Err(e) => {
                    log::info!(target: "server", "Failed to listen on {address}: {e}");
                    conflict |= port == 0 && !listeners.is_empty() && e.kind() == std::io::ErrorKind::AddrInUse;
                    *last_error = Some(e);
                }
            }
        }
        result = (listeners, chosen);
        if !conflict {
            break;
        }
    }
    result
}

fn listen_loop(listener: TcpListener, events: Sender<Event>, accepting: Arc<AtomicBool>) {
    while accepting.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, end_point)) => {
                if stream.set_nonblocking(false).and_then(|()| stream.set_nodelay(true)).is_ok() {
                    let _ = events.send(Event::Connect(Box::new(stream), ClientOrigin::Network(end_point)));
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Hands the sessions and datagrams of the WebTransport endpoint to the server thread as events.
struct WebTransportEvents {
    events: Sender<Event>,
    /// The server's start, for the arrival time of datagrams.
    start: Instant,
    asset_proxy: bool,
    relay: Option<&'static Relay>,
}

impl SessionHandler for WebTransportEvents {
    fn session(&self, id: u64, session: webtransport::Session) {
        let _ = self.events.send(Event::WebTransport(id, session));
    }

    fn datagram(&self, id: u64, data: Vec<u8>) {
        let received_ms = run_time(self.start);
        let _ = self.events.send(Event::Datagram {
            session: id,
            data,
            received_ms,
        });
    }

    fn serves_assets(&self) -> bool {
        true
    }

    fn asset_request(&self, remote: SocketAddr, request: String, response: webtransport::AssetResponse) {
        if rustora_net::assets::map_download_uid(&request).is_some() || rustora_net::assets::map_query_uids(&request).is_some() {
            let _ = self.events.send(Event::MapRequest {
                remote,
                url: request,
                response,
            });
        } else if self.asset_proxy {
            AssetProxy::shared().handle(remote, request, response);
        } else {
            map_files::deny(response);
        }
    }

    fn open_relay(&self, remote: SocketAddr, target: &str) -> Result<Box<dyn ByteStream>, webtransport::RelayRefusal> {
        self.relay.ok_or(webtransport::RelayRefusal::Denied)?.open(remote, target)
    }

    fn relay(&self, session: webtransport::RelaySession) {
        let remote = session.remote;
        if let Err(e) = std::thread::Builder::new()
            .name("Relay".into())
            .spawn(move || crate::relay::serve(session))
        {
            log::warn!(target: "server", "Relay session from {remote} failed: {e}");
        }
    }
}

/// Opens the WebTransport endpoint on the UDP port with the number of the TCP port, or hands the sessions of the
/// endpoint `previous` of the last Server object to this one. A server without an endpoint still serves TCP clients.
fn start_web_transport(
    settings: &ServerSettings,
    game_mod: &ServerMod,
    events: Sender<Event>,
    start: Instant,
    previous: Option<ServerEndpoint>,
) -> Option<ServerEndpoint> {
    let manifest = &game_mod.data.manifest;
    let version = &manifest.metadata.version;
    let relay = settings.relay.then(|| {
        Relay::shared(&rustora_net::game_server::server_list_url(
            rustora_net::web::SERVER_LIST_URL,
            version,
            &manifest.id,
            version,
        ))
    });
    let handler = Arc::new(WebTransportEvents {
        events,
        start,
        asset_proxy: settings.asset_proxy,
        relay,
    });
    if let Some(endpoint) = previous {
        endpoint.set_handler(handler);
        return Some(endpoint);
    }
    let certificate = match &settings.web_transport_certificate {
        Some((certificate, key)) => webtransport::Certificate::Files {
            certificate: certificate.clone(),
            key: key.clone(),
        },
        None => webtransport::Certificate::SelfSigned,
    };
    match ServerEndpoint::start(settings.listen_port, certificate, handler) {
        Ok(endpoint) => {
            log::info!(target: "server", "WebTransport on UDP port {}", settings.listen_port);
            Some(endpoint)
        }
        Err(e) => {
            log::warn!(target: "server", "No WebTransport on UDP port {}: {e}", settings.listen_port);
            None
        }
    }
}

/// Connects a client in the same process to a server through an in-memory pipe.
#[derive(Clone)]
pub struct LocalConnector {
    events: Sender<Event>,
}

impl LocalConnector {
    /// The client end of a new connection, or `None` once the server is gone.
    pub fn connect(&self) -> Option<PipeEnd> {
        let (client, server) = pipe();
        self.events.send(Event::Connect(Box::new(server), ClientOrigin::InProcess)).ok()?;
        Some(client)
    }

    /// `Shutdown`: ends the server, which closes its connections.
    pub fn shutdown(&self) {
        let _ = self.events.send(Event::Shutdown);
    }
}

/// The outcome of a player, for `GameInformation.Player` of the win and loss tracking.
struct WorldPlayer {
    client_index: i32,
    team: i32,
    undecided: bool,
}

/// `AnyUndefinedWinStates`: true while more than one side is undecided.
fn any_undecided_opponents(players: &[Option<WorldPlayer>]) -> bool {
    let mut last_team = -1;
    for p in players.iter().flatten().filter(|p| p.undecided) {
        if last_team >= 0 && (p.team != last_team || p.team == 0) {
            return true;
        }
        last_team = p.team;
    }
    false
}

pub struct Server {
    pub settings: ServerSettings,
    pub game_mod: ServerMod,
    pub map: Rc<MapInfo>,
    pub lobby: Session,
    pub conns: Vec<Connection>,
    pub state: ServerState,
    pub random: MersenneTwister,
    pub order_latency: i32,
    pub temp_bans: Vec<String>,
    /// The player names that an admin banned with `kick <index> <temp ban> True`, a rustora extension.
    pub temp_name_bans: Vec<String>,
    /// The banned player names whose later joins also ban the address of the joining client, set with
    /// `kick <index> <temp ban> True True`, a rustora extension.
    pub auto_ban_ips_by_nickname: Vec<String>,
    /// `MapPool`: the maps an independent server offers. Other servers offer every map.
    pub map_pool: Option<IndexSet<String>>,
    pub vote_kick: VoteKickTracker,
    pub(crate) master_server: MasterServerPinger,
    pending_authentication: HashMap<i32, Client>,
    port_forward: Option<PortForward>,
    /// The WebTransport endpoint of a multiplayer server, if it could open its port.
    web_transport: Option<ServerEndpoint>,
    world_players: Vec<Option<WorldPlayer>>,
    sync_for_frame: HashMap<i32, Vec<u8>>,
    last_defeat_state_frame: i32,
    last_defeat_state: u64,
    message_tracker: HashMap<i32, Vec<u64>>,
    order_buffer: Option<OrderBuffer>,
    /// How long new frames and acknowledgements for a WebTransport client wait at most for a frame with the orders of
    /// all clients, see `DatagramState::time_to_flush`.
    datagram_coalescing: Duration,
    start: Instant,
    next_player_index: i32,
    events_tx: Sender<Event>,
    events_rx: Receiver<Event>,
    accepting: Arc<AtomicBool>,
    listener_threads: Vec<JoinHandle<()>>,
    ping_updated: Instant,
    last_ping: u64,
    is_initial_ping: bool,
    last_conn_report: u64,
    game_save: Option<GameSave>,
    /// `GeoIP.database`, loaded for multiplayer servers.
    geoip: Option<GeoIp>,
    /// The software that clients announced with the `ClientSoftware` extension.
    pub(crate) client_software: IndexMap<i32, String>,
    /// The average ping round trip of each client in milliseconds.
    latencies: HashMap<i32, i32>,
    /// The longest time a packet waited before the server handled it, since the last lag report.
    max_packet_delay: u64,
    /// When the last lag report went out, in `run_time` milliseconds.
    last_lag_report: u64,
    /// When the next `SyncLatency` is due in the lobby.
    next_latency_sync: Instant,
    forensics: Forensics,
}

/// Whether the order data that client `from` sends parses as orders or a sync hash for the other clients, which
/// parse it the same way and would treat a malformed packet as an error. Client 0 shares its index with the server,
/// so the check also keeps it from sending server packets like an `Ack`. A rustora addition: OpenRA forwards the data
/// unchecked.
fn is_forwardable(from: i32, frame: i32, data: &[u8]) -> bool {
    let mut packet = frame.to_le_bytes().to_vec();
    packet.extend_from_slice(data);
    matches!(Packet::parse(from, &packet), Ok(Packet::Orders(_) | Packet::Sync { .. }))
}

impl Server {
    /// Opens the listeners and selects the initial map, like the constructor and `LobbyCommands.ServerStarted`.
    pub fn new(settings: ServerSettings, game_mod: ServerMod) -> Result<Server, String> {
        Server::with_web_transport(settings, game_mod, None)
    }

    /// A server that takes over the WebTransport endpoint `web_transport` of the last Server object of an independent
    /// server, see [`Server::take_web_transport`], so that its relay sessions and asset downloads keep running.
    pub fn with_web_transport(
        mut settings: ServerSettings,
        mut game_mod: ServerMod,
        web_transport: Option<ServerEndpoint>,
    ) -> Result<Server, String> {
        let (events_tx, events_rx) = channel();
        let accepting = Arc::new(AtomicBool::new(true));
        let mut listener_threads = Vec::new();
        let mut last_error = None;
        let independent = settings.server_type == ServerType::Independent;
        let is_multiplayer = settings.server_type != ServerType::SinglePlayer;
        if is_multiplayer {
            let addresses = [IpAddr::V6(Ipv6Addr::UNSPECIFIED), IpAddr::V4(Ipv4Addr::UNSPECIFIED)];
            let (listeners, port) = open_listeners(&addresses, settings.listen_port, &mut last_error);
            settings.listen_port = port;
            for l in listeners {
                let (tx, flag) = (events_tx.clone(), accepting.clone());
                listener_threads.push(std::thread::spawn(move || listen_loop(l, tx, flag)));
            }
            if listener_threads.is_empty() {
                return Err(last_error.map_or_else(|| "no listeners".to_string(), |e| e.to_string()));
            }
        }

        let clock = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let random_seed = settings.seed.unwrap_or(clock as i32);
        let mut random = MersenneTwister::new(settings.seed.unwrap_or((clock >> 20) as i32));

        let clean_name = sanitized_name(&settings.name);
        settings.name = if clean_name.trim().is_empty() && !is_multiplayer {
            LOCAL_GAME_NAME.to_string()
        } else if clean_name.trim().is_empty() {
            format!("{DEFAULT_PLAYER_NAME}'s Game")
        } else {
            clean_name
        };

        let map_pool: Option<IndexSet<String>> = match (independent, settings.map_pool.is_empty()) {
            (false, _) => None,
            (true, true) => Some(game_mod.lobby_maps().into_iter().collect()),
            (true, false) => Some(settings.map_pool.iter().filter(|m| game_mod.map_exists(m)).cloned().collect()),
        };
        let known = settings
            .map
            .as_deref()
            .and_then(|m| game_mod.resolve_map(m))
            .filter(|uid| map_pool.as_ref().is_none_or(|p| p.contains(uid)));
        let uid = known
            .or_else(|| {
                let candidates = map_pool.clone().unwrap_or_else(|| game_mod.lobby_maps().into_iter().collect());
                let n = candidates.len() as i32;
                candidates.get_index(random.next_max(n) as usize).cloned()
            })
            .ok_or("Unable to resolve a valid initial map")?;
        settings.map = Some(uid.clone());
        let map = game_mod.map_info(&uid)?;

        let mut lobby = Session {
            global_settings: Global {
                random_seed,
                server_name: Some(settings.name.clone()),
                enable_singleplayer: settings.enable_singleplayer || !independent,
                enable_sync_reports: settings.enable_sync_reports,
                game_uid: Some(random_guid(&mut random)),
                independent_server: independent,
                map: Some(uid),
                map_status: map.status,
                ..Default::default()
            },
            slots: map
                .players
                .values()
                .filter_map(make_slot)
                .map(|s| (s.player_reference.clone(), s))
                .collect(),
            ..Default::default()
        };
        map.load_map_settings(&mut lobby);
        let master_server = MasterServerPinger::start(&mut random, is_multiplayer);
        let start = Instant::now();
        let web_transport = (is_multiplayer && settings.enable_web_transport)
            .then(|| start_web_transport(&settings, &game_mod, events_tx.clone(), start, web_transport))
            .flatten();
        let port_forward = if settings.discover_nat_devices && is_multiplayer {
            PortForward::try_forward(settings.listen_port, settings.nat_port_mapping_lifetime, web_transport.is_some())
                .inspect_err(|e| log::info!(target: "nat", "Port forwarding failed: {e}"))
                .ok()
        } else {
            None
        };
        let geoip = (is_multiplayer && settings.enable_geoip)
            .then(|| GeoIp::load(&game_mod.data.platform.engine_dir.join(geoip::DATABASE_FILE)))
            .flatten();
        log::info!(target: "server", "Initial mod: {}", game_mod.data.manifest.id);
        log::info!(target: "server", "Initial map: {}", map.uid);

        Ok(Server {
            settings,
            game_mod,
            map,
            lobby,
            conns: Vec::new(),
            state: ServerState::WaitingPlayers,
            random,
            order_latency: 1,
            temp_bans: Vec::new(),
            temp_name_bans: Vec::new(),
            auto_ban_ips_by_nickname: Vec::new(),
            map_pool,
            vote_kick: VoteKickTracker::default(),
            master_server,
            pending_authentication: HashMap::default(),
            port_forward,
            web_transport,
            world_players: Vec::new(),
            sync_for_frame: HashMap::default(),
            last_defeat_state_frame: 0,
            last_defeat_state: 0,
            message_tracker: HashMap::default(),
            order_buffer: None,
            datagram_coalescing: Duration::from_millis(40) * COALESCING_FRAMES,
            start,
            next_player_index: 0,
            events_tx,
            events_rx,
            accepting,
            listener_threads,
            ping_updated: Instant::now(),
            last_ping: 0,
            is_initial_ping: true,
            last_conn_report: 0,
            game_save: None,
            geoip,
            client_software: IndexMap::default(),
            latencies: HashMap::default(),
            max_packet_delay: 0,
            last_lag_report: 0,
            next_latency_sync: Instant::now(),
            forensics: Forensics::default(),
        })
    }

    /// Processes events until the game has started and all clients have left.
    pub fn run(&mut self) {
        if self.settings.advertise_online {
            self.forensics
                .look_up_master_server(run_time(self.start), &self.settings.server_advertise_url);
        }
        while self.state != ServerState::ShuttingDown {
            let timeout = self.time_to_flush_datagrams().min(self.time_to_latency_sync());
            if let Ok(e) = self.events_rx.recv_timeout(timeout) {
                self.handle_event(e);
                let more: Vec<Event> = self.events_rx.try_iter().take(EVENT_BATCH).collect();
                for e in more {
                    self.handle_event(e);
                }
            }
            self.flush_datagrams();
            self.pinger_tick();
            self.idle_tick();
            self.vote_kick_tick();
            self.master_server_tick();
            self.irc_tick();
            if let Some(forward) = &mut self.port_forward {
                forward.renew_if_due();
            }
            self.lag_report_tick();
            self.latency_sync_tick();
            if self.state == ServerState::GameStarted {
                self.send_tick_scales();
                if self.conns.is_empty() {
                    log::info!(target: "server", "No one is playing, shutting down...");
                    self.state = ServerState::ShuttingDown;
                }
            }
        }
        self.master_server_shutdown();
        if let Some(Err(e)) = self.port_forward.take().map(|p| p.remove()) {
            log::info!(target: "nat", "Port removal failed: {e}");
        }
        self.accepting.store(false, Ordering::Relaxed);
        for t in self.listener_threads.drain(..) {
            let _ = t.join();
        }
        for c in &mut self.conns {
            c.dispose();
        }
        self.conns.clear();
        if self.settings.server_type != ServerType::Independent {
            self.web_transport = None;
        }
    }

    /// The WebTransport endpoint of an independent server after [`Server::run`], for the next Server object.
    pub fn take_web_transport(&mut self) -> Option<ServerEndpoint> {
        self.web_transport.take()
    }

    /// The last frame for which all clients have sent their orders. A WebTransport client gets a batch when it grows.
    fn complete_frame(&self) -> i32 {
        let frames = self.conns.iter().filter(|c| c.validated).map(|c| c.last_orders_frame);
        frames.min().unwrap_or(0)
    }

    /// How long the server may wait for events before a WebTransport client needs a datagram, at most a second.
    fn time_to_flush_datagrams(&self) -> Duration {
        let now = Instant::now();
        let (frame, coalescing) = (self.complete_frame(), self.datagram_coalescing);
        let datagrams = self.conns.iter().filter_map(|c| c.datagrams.as_ref());
        datagrams
            .flat_map(|d| {
                let flush = d.active.then(|| d.time_to_flush(now, frame, coalescing)).flatten();
                [flush, d.time_to_ping(now)]
            })
            .flatten()
            .fold(Duration::from_secs(1), Duration::min)
    }

    /// Sends the due datagrams and pings, and the frames that do not fit into a datagram over the stream.
    fn flush_datagrams(&mut self) {
        let now = Instant::now();
        let now_ms = run_time(self.start);
        let (latency, frame, coalescing) = (self.order_latency, self.complete_frame(), self.datagram_coalescing);
        for c in &mut self.conns {
            let Some(d) = c.datagrams.as_mut() else {
                continue;
            };
            d.send_ping(now, now_ms);
            if d.active
                && let Some(packet) = d.flush(latency, frame, coalescing, now)
            {
                c.try_send_data(create_frame(0, 0, &packet));
            }
        }
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::Connect(socket, origin) => self.accept_connection(socket, origin, None),
            Event::WebTransport(session, s) => {
                let datagrams = DatagramState::new(session, s.datagrams);
                self.accept_connection(Box::new(s.stream), ClientOrigin::Network(s.remote), Some(datagrams));
            }
            Event::MapRequest { remote, url, response } => {
                let answer = match rustora_net::assets::map_query_uids(&url) {
                    Some(uids) => self.game_mod.map_details(&uids).map(map_files::Answer::Details),
                    None => rustora_net::assets::map_download_uid(&url)
                        .and_then(|uid| self.game_mod.map_file(uid))
                        .map(map_files::Answer::File),
                };
                map_files::serve(remote, url, answer, self.settings.asset_proxy, response);
            }
            Event::Datagram {
                session,
                data,
                received_ms,
            } => {
                let player = self
                    .conns
                    .iter_mut()
                    .find(|c| c.datagrams.as_ref().is_some_and(|d| d.session == session));
                if let Some(c) = player {
                    c.record_response(received_ms);
                    if let Some(d) = c.datagrams.as_mut() {
                        d.count_received(data.len());
                    }
                    let player_index = c.player_index;
                    self.receive_datagram(player_index, &data, received_ms);
                }
            }
            Event::Packet {
                player_index,
                frame,
                data,
                received_ms,
            } => {
                let delay = run_time(self.start).saturating_sub(received_ms);
                self.max_packet_delay = self.max_packet_delay.max(delay);
                self.receive_orders(player_index, frame, &data, true);
            }
            Event::Ping { player_index, history, .. } => {
                if self.conn(player_index).is_some_and(|c| c.datagrams.is_none()) {
                    self.receive_ping(player_index, &history);
                }
            }
            Event::Disconnect { player_index, reason } => {
                if let Some(c) = self.conn_mut(player_index) {
                    c.drop_reason.get_or_insert(reason);
                }
                self.drop_client(player_index);
            }
            Event::OversizedFrame {
                player_index,
                length,
                frame,
            } => {
                let origin = self.conn(player_index).map(|c| c.origin.to_string()).unwrap_or_default();
                let mut bytes = self.conn(player_index).and_then(|c| c.capture.clone()).unwrap_or_default();
                bytes.extend_from_slice(&length.to_le_bytes());
                bytes.extend_from_slice(&frame.to_le_bytes());
                let capture = save_capture(&self.captures_dir(), player_index, &origin, &bytes);
                let what = format!("frame of {length} bytes over the limit");
                log_malformed(&what, player_index, &origin, frame, &[], capture.as_deref());
                if let Some(c) = self.conn_mut(player_index) {
                    c.drop_reason = Some("oversized frame".into());
                }
            }
            Event::Authenticated { player_index, profile } => self.finish_authentication(player_index, profile),
            Event::MasterServerMessage(key) => self.send_fluent_message(&key, &[]),
            Event::Shutdown => self.state = ServerState::ShuttingDown,
        }
    }

    fn send_tick_scales(&mut self) {
        let scales = self.order_buffer.as_mut().map_or_else(Vec::new, OrderBuffer::get_tick_scales);
        for (player_index, scale) in scales {
            if self.conn(player_index).is_some_and(|c| c.validated) {
                self.dispatch_frame_to_client(player_index, create_tick_scale_frame(scale));
            }
        }
    }

    /// The directory of the captures of malformed packets.
    fn captures_dir(&self) -> PathBuf {
        rustora_core::own_files::logs_dir(&self.settings.support_dir).join(crate::forensics::CHANNEL)
    }

    /// `IsMultiplayer`.
    pub fn is_multiplayer(&self) -> bool {
        self.settings.server_type != ServerType::SinglePlayer
    }

    /// The connector of a client in the same process.
    pub fn local_connector(&self) -> LocalConnector {
        LocalConnector {
            events: self.events_tx.clone(),
        }
    }

    /// The mod of the server after its game, for the next server.
    pub fn into_mod(self) -> ServerMod {
        self.game_mod
    }

    fn is_independent(&self) -> bool {
        self.settings.server_type == ServerType::Independent
    }

    pub fn conn(&self, player_index: i32) -> Option<&Connection> {
        self.conns.iter().find(|c| c.player_index == player_index)
    }

    fn conn_mut(&mut self, player_index: i32) -> Option<&mut Connection> {
        self.conns.iter_mut().find(|c| c.player_index == player_index)
    }

    pub fn is_validated(&self, player_index: i32) -> bool {
        self.conn(player_index).is_some_and(|c| c.validated)
    }

    pub fn choose_free_player_index(&mut self) -> i32 {
        let i = self.next_player_index;
        self.next_player_index += 1;
        i
    }

    fn accept_connection(&mut self, socket: Box<dyn ByteStream>, origin: ClientOrigin, datagrams: Option<DatagramState>) {
        if self.state != ServerState::WaitingPlayers {
            socket.shutdown_stream();
            return;
        }
        let bytes: Vec<u8> = (0..256).map(|_| self.random.next() as u8).collect();
        let token = base64::engine::general_purpose::STANDARD.encode(bytes);
        let index = self.choose_free_player_index();
        let mut conn = match Connection::new(
            index,
            token.clone(),
            socket,
            origin,
            self.events_tx.clone(),
            self.start,
            self.is_multiplayer(),
            datagrams.is_none(),
        ) {
            Ok(c) => c,
            Err(e) => {
                log::info!(target: "server", "Handshake failed: {e}");
                return;
            }
        };
        let mut hello = HANDSHAKE_PROTOCOL.to_le_bytes().to_vec();
        hello.extend_from_slice(&index.to_le_bytes());
        conn.try_send_data(hello);
        let offer = self.web_transport.as_ref().filter(|_| datagrams.is_none());
        let request = HandshakeRequest {
            mod_id: Some(self.game_mod.data.manifest.id.clone()),
            version: Some(self.game_mod.data.manifest.metadata.version.clone()),
            auth_token: Some(token),
            web_transport_port: offer.map_or(0, |_| self.settings.listen_port as i32),
            web_transport_protocol: offer.map_or(0, |_| rustora_net::compact::PROTOCOL_VERSION),
            web_transport_certificate_hash: offer.and_then(ServerEndpoint::certificate_hash),
        };
        let order = RawOrder::handshake("HandshakeRequest", &request.serialize());
        conn.try_send_data(create_frame(0, 0, &order.serialize()));
        let transport = if datagrams.is_some() { " over WebTransport" } else { "" };
        log::info!(target: "server", "Client {index}: Connection from {}{transport}.", conn.origin);
        conn.datagrams = datagrams;
        if let Some(ip) = conn.origin.ip() {
            let now = run_time(self.start);
            self.forensics.look_up_master_server(now, &self.settings.server_advertise_url);
            self.forensics.connected(now, ip);
        }
        self.conns.push(conn);
    }

    fn reject(&mut self, player_index: i32, order: &str, message: &str, reason: &str) {
        if let Some(c) = self.conn(player_index) {
            log::info!(target: "server", "Rejected connection from {}; {reason}.", c.origin);
        }
        self.send_order_to(player_index, order, message);
        self.drop_client(player_index);
    }

    /// `ValidateClient`.
    fn validate_client(&mut self, player_index: i32, data: &str, name: &str) {
        if self.state == ServerState::GameStarted {
            return self.reject(
                player_index,
                "ServerError",
                "notification-error-game-started",
                "game is already started",
            );
        }
        let handshake = match HandshakeResponse::deserialize(data, name) {
            Ok(h) => h,
            Err(e) => {
                log::info!(target: "server", "Dropping connection because an error occurred: {e}");
                return self.drop_client(player_index);
            }
        };
        let password = handshake.password.as_deref().unwrap_or("");
        if !self.settings.password.is_empty() && password != self.settings.password {
            let message = if password.is_empty() {
                "notification-requires-password"
            } else {
                "notification-incorrect-password"
            };
            return self.reject(player_index, "AuthenticationError", message, "wrong password");
        }
        let Some(ip) = self.conn(player_index).map(|c| c.origin.ip()) else {
            return;
        };
        let manifest = &self.game_mod.data.manifest;
        if handshake.mod_id.as_deref() != Some(manifest.id.as_str()) {
            return self.reject(player_index, "ServerError", "notification-incompatible-mod", "mods do not match");
        }
        if handshake.version.as_deref() != Some(manifest.metadata.version.as_str()) {
            return self.reject(
                player_index,
                "ServerError",
                "notification-incompatible-version",
                "not running the same version",
            );
        }
        if handshake.orders_protocol != ORDERS_PROTOCOL {
            return self.reject(
                player_index,
                "ServerError",
                "notification-incompatible-protocol",
                "incompatible orders protocol",
            );
        }
        if let Some(ip_text) = ip.map(|ip| ip.to_string()) {
            if self.settings.ban.contains(&ip_text) {
                return self.reject(player_index, "ServerError", "notification-you-were-banned", "banned");
            }
            if self.temp_bans.contains(&ip_text) {
                return self.reject(player_index, "ServerError", "notification-you-were-temp-banned", "banned");
            }
        }
        let name = sanitized_player_name(handshake.client.name.as_deref().unwrap_or(""));
        if self.temp_name_bans.contains(&name) {
            if self.auto_ban_ips_by_nickname.contains(&name)
                && let Some(ip_text) = ip.map(|ip| ip.to_string()).filter(|t| !self.temp_bans.contains(t))
            {
                self.temp_bans.push(ip_text);
            }
            return self.reject(player_index, "ServerError", "notification-you-were-temp-banned", "name banned");
        }
        let client = Client {
            name: Some(name),
            anonymized_ip_address: ip
                .filter(|_| self.is_multiplayer() && self.settings.share_anonymized_ips)
                .and_then(anonymize_ip),
            location: ip.and_then(|ip| self.geoip.as_ref()?.lookup_country(ip)),
            index: player_index,
            preferred_color: handshake.client.preferred_color,
            color: handshake.client.color,
            faction: Some("Random".to_string()),
            state: ClientState::Invalid,
            ..Default::default()
        };
        let (fingerprint, signature) = (
            handshake.fingerprint.unwrap_or_default(),
            handshake.auth_signature.unwrap_or_default(),
        );
        if !self.is_multiplayer() {
            self.complete_connection(
                player_index,
                Client {
                    fingerprint: (!fingerprint.is_empty()).then_some(fingerprint),
                    ..client
                },
            );
        } else if !fingerprint.is_empty() && !signature.is_empty() {
            self.start_authentication(player_index, client, fingerprint, signature);
        } else if self.authentication_required() {
            self.reject(
                player_index,
                "ServerError",
                "notification-requires-authentication",
                "not authenticated",
            );
        } else {
            self.complete_connection(player_index, client);
        }
    }

    pub(crate) fn authentication_required(&self) -> bool {
        self.is_independent() && (self.settings.require_authentication || !self.settings.profile_id_whitelist.is_empty())
    }

    /// Looks up the player profile on a thread; [`Event::Authenticated`] continues on the server thread.
    fn start_authentication(&mut self, player_index: i32, mut client: Client, fingerprint: String, signature: String) {
        let Some(token) = self.conn(player_index).map(|c| c.auth_token.clone()) else {
            return;
        };
        client.fingerprint = Some(fingerprint.clone());
        self.pending_authentication.insert(player_index, client);
        let url = format!("{}{fingerprint}", self.settings.player_profile_url);
        let events = self.events_tx.clone();
        std::thread::spawn(move || {
            let profile = rustora_net::web::get(&url).and_then(|yaml| check_profile(&yaml, &token, &signature));
            let _ = events.send(Event::Authenticated { player_index, profile });
        });
    }

    fn finish_authentication(&mut self, player_index: i32, profile: Result<PlayerProfile, String>) {
        let Some(mut client) = self.pending_authentication.remove(&player_index) else {
            return;
        };
        if self.conn(player_index).is_none() {
            return;
        }
        let profile_id = match &profile {
            Ok(p) => {
                log::info!(target: "server",
                    "Client {player_index} authenticated as {} (UID {})",
                    p.profile_name.as_deref().unwrap_or(""),
                    p.profile_id
                );
                Some(p.profile_id)
            }
            Err(e) => {
                log::info!(target: "server", "Client {player_index} failed to authenticate: {e}");
                client.fingerprint = None;
                None
            }
        };
        let independent = self.is_independent();
        let settings = &self.settings;
        let blacklisted = independent && profile_id.is_some_and(|id| settings.profile_id_blacklist.contains(&id));
        let not_whitelisted = independent
            && !settings.profile_id_whitelist.is_empty()
            && profile_id.is_none_or(|id| !settings.profile_id_whitelist.contains(&id));
        if profile_id.is_none() && self.authentication_required() {
            self.reject(
                player_index,
                "ServerError",
                "notification-requires-authentication",
                "not authenticated",
            );
        } else if blacklisted || not_whitelisted {
            self.reject(
                player_index,
                "ServerError",
                "notification-no-permission-to-join",
                "not permitted by the profile lists",
            );
        } else {
            self.complete_connection(player_index, client);
        }
    }

    fn complete_connection(&mut self, player_index: i32, mut client: Client) {
        let greet = self.dummy_present();
        client.slot = self.lobby.first_empty_slot();
        client.is_admin = !self.lobby.clients.iter().any(|c| c.is_admin);
        if client.is_observer() && !self.lobby.global_settings.allow_spectators {
            self.send_order_to(player_index, "ServerError", "notification-game-full");
            return self.drop_client(player_index);
        }
        match client.slot.as_ref().and_then(|s| self.map.players.get(s)) {
            Some(pr) => sync_client_to_player_reference(&mut client, pr),
            None => client.color = WHITE,
        }
        let name = client.name.clone().unwrap_or_default();
        let is_admin = client.is_admin;
        self.lobby.clients.push(client);
        if let Some(c) = self.conn_mut(player_index) {
            c.validated = true;
            c.capture = None;
            if let Some(d) = c.datagrams.as_mut() {
                d.start_pings(Instant::now());
            }
            log::info!(target: "server", "Client {player_index}: Accepted connection from {}.", c.origin);
        }
        if let Some(fingerprint) = self.lobby.clients.last().and_then(|c| c.fingerprint.as_deref()) {
            log::info!(target: "server", "Client {player_index}: Player fingerprint is {fingerprint}.");
        }
        let join_cooldown = self.settings.flood_limit_join_cooldown;
        if !is_admin && join_cooldown > 0 {
            self.disable_chat_ui(player_index, join_cooldown);
        }
        self.client_joined(player_index);
        self.apply_initial_lobby(player_index);
        self.sync_lobby_info();
        self.send_fluent_message("notification-joined", &[("player", (&name).into())]);
        if greet {
            self.dummy_greet(player_index);
        }

        if self.is_independent() {
            let motd_file = self.settings.support_dir.join("motd.txt");
            if !motd_file.exists() {
                let _ = std::fs::create_dir_all(&self.settings.support_dir);
                let _ = std::fs::write(&motd_file, DEFAULT_MOTD);
            }
            let motd = std::fs::read_to_string(&motd_file).unwrap_or_else(|_| DEFAULT_MOTD.to_string());
            if !motd.is_empty() {
                self.send_order_to(player_index, "Message", &motd);
            }
        }
        let map = self.map.clone();
        if self.lobby.global_settings.map_status & MAP_STATUS_UNSAFE_CUSTOM_RULES != 0 {
            self.send_fluent_message_to(player_index, "notification-custom-rules", &[]);
        }
        if !self.lobby.global_settings.enable_singleplayer {
            self.send_fluent_message_to(player_index, "notification-two-humans-required", &[]);
        } else if map.players.values().filter(|p| p.playable).all(|p| !p.allow_bots) {
            self.send_fluent_message_to(player_index, "notification-map-bots-disabled", &[]);
        }
    }

    /// `DispatchFrameToClient`: drops the client if sending fails. The in-game frames of a WebTransport client that
    /// switched to datagrams go to its datagram queue instead.
    pub(crate) fn dispatch_frame_to_client(&mut self, player_index: i32, frame: Vec<u8>) {
        if let Some(d) = self.conn_mut(player_index).and_then(|c| c.datagrams.as_mut()).filter(|d| d.active)
            && let Some((from, number, data)) = split_frame(&frame).filter(|(_, number, _)| *number != 0)
        {
            d.push(from, number, data, Instant::now());
            return;
        }
        let sent = self.conn(player_index).is_some_and(|c| c.try_send_data(frame));
        if !sent {
            self.drop_client(player_index);
            log::info!(target: "server", "Dropping client {player_index} because dispatching orders failed!");
        }
    }

    fn validated_conn_indices(&self) -> Vec<i32> {
        self.conns.iter().filter(|c| c.validated).map(|c| c.player_index).collect()
    }

    /// `DispatchOrdersToClients`: forwards a client's orders to the other validated clients.
    pub fn dispatch_orders_to_clients(&mut self, from: i32, frame: i32, data: &[u8]) {
        self.forensics.forwarded(run_time(self.start), from, frame, data);
        let frame_data = create_frame(from, frame, data);
        for c in self.validated_conn_indices() {
            if c != from {
                self.dispatch_frame_to_client(c, frame_data.clone());
            }
        }
        self.record_order(frame, data, from);
    }

    /// `DispatchServerOrdersToClients`.
    pub fn dispatch_server_orders_to_clients(&mut self, frame: i32, data: &[u8]) {
        let frame_data = create_frame(0, frame, data);
        for c in self.validated_conn_indices() {
            self.dispatch_frame_to_client(c, frame_data.clone());
        }
        self.record_order(frame, data, 0);
    }

    /// `RecordOrder` without a replay recorder: tracks defeats through the sync packets.
    fn record_order(&mut self, frame: i32, data: &[u8], from: i32) {
        if data.first() != Some(&order_type::SYNC_HASH) {
            return;
        }
        if data.len() == SYNC_HASH_ORDER_LENGTH {
            self.handle_sync_order(frame, data);
        } else {
            log::info!(target: "server",
                "Dropped sync order with length {} from client {from}. Expected length {SYNC_HASH_ORDER_LENGTH}.",
                data.len()
            );
        }
    }

    /// `HandleSyncOrder`. The first client's sync packet of a frame decides; others only detect a desync.
    fn handle_sync_order(&mut self, frame: i32, packet: &[u8]) {
        if let Some(existing) = self.sync_for_frame.get(&frame) {
            if existing != packet {
                log::info!(target: "server", "Out of sync detected at frame {frame}");
            }
            return;
        }
        let defeat_state = u64::from_le_bytes(packet[5..13].try_into().expect("sync order length"));
        if frame > self.last_defeat_state_frame && self.last_defeat_state != defeat_state {
            let new_defeats = defeat_state & !self.last_defeat_state;
            for i in 0..self.world_players.len().min(64) {
                if new_defeats & (1u64 << i) != 0 {
                    self.set_player_defeat(i);
                }
            }
            self.last_defeat_state = defeat_state;
            self.last_defeat_state_frame = frame;
        }
        self.sync_for_frame.insert(frame, packet.to_vec());
    }

    /// `SetPlayerDefeat`: when only one side remains, its players have won.
    fn set_player_defeat(&mut self, player_index: usize) {
        let Some(Some(player)) = self.world_players.get_mut(player_index) else {
            return;
        };
        if !player.undecided {
            return;
        }
        player.undecided = false;
        if !any_undecided_opponents(&self.world_players) {
            for p in self.world_players.iter_mut().flatten() {
                p.undecided = false;
            }
        }
    }

    /// `HasClientWonOrLost`: also true for clients without a player.
    pub fn has_client_won_or_lost(&self, client_index: i32) -> bool {
        self.world_players
            .iter()
            .flatten()
            .find(|p| p.client_index == client_index)
            .is_none_or(|p| !p.undecided)
    }

    /// `ICreatePlayersInfo.CreateServerPlayers` without the resolved factions and spawn points, which only
    /// replay metadata uses: the padded player list with the indexes of `world.Players` on the clients.
    fn create_world_players(&mut self) {
        self.world_players = self.map.players.values().filter(|p| !p.playable).map(|_| None).collect();
        for slot in self.lobby.slots.keys() {
            if let Some(c) = self.lobby.client_in_slot(slot) {
                self.world_players.push(Some(WorldPlayer {
                    client_index: c.index,
                    team: c.team,
                    undecided: true,
                }));
            }
        }
        self.world_players.push(None);
    }

    /// `PlayerMessageTracker.DisableChatUI`.
    fn disable_chat_ui(&mut self, player_index: i32, time: u64) {
        let order = RawOrder {
            extra_data: time as u32,
            ..RawOrder::new("DisableChatEntry")
        };
        self.dispatch_frame_to_client(player_index, create_frame(0, 0, &order.serialize()));
    }

    /// `PlayerMessageTracker.IsPlayerAtFloodLimit`.
    fn is_player_at_flood_limit(&mut self, player_index: i32) -> bool {
        let Some(time) = self.conn(player_index).map(|c| c.connection_timer()) else {
            return true;
        };
        let is_admin = self.lobby.client_with_index(player_index).is_some_and(|c| c.is_admin);
        let interval = self.settings.flood_limit_interval;
        let count = self.settings.flood_limit_message_count;
        let tracker = self.message_tracker.entry(player_index).or_default();
        tracker.retain(|t| t + interval >= time);
        let remaining = |cooldown: u64| (cooldown.saturating_sub(time).saturating_add(999) / 1000) as i64;
        let blocked_until = if !is_admin && time < self.settings.flood_limit_join_cooldown {
            Some(self.settings.flood_limit_join_cooldown)
        } else if tracker.len() >= count {
            Some(tracker.first().map_or(0, |t| t + interval))
        } else {
            None
        };
        if let Some(until) = blocked_until {
            self.send_fluent_message_to(
                player_index,
                "notification-chat-temp-disabled",
                &[("remaining", remaining(until).into())],
            );
            return true;
        }
        tracker.push(time);
        if tracker.len() >= count {
            let delta = self.settings.flood_limit_cooldown.saturating_sub(interval);
            tracker.iter_mut().for_each(|t| *t = time + delta);
            self.disable_chat_ui(player_index, self.settings.flood_limit_cooldown);
        }
        false
    }

    pub(crate) fn run_time(&self) -> u64 {
        run_time(self.start)
    }

    pub(crate) fn events_sender(&self) -> Sender<Event> {
        self.events_tx.clone()
    }

    fn broadcast_order(&mut self, order: &str, text: &str) {
        self.dispatch_server_orders_to_clients(0, &RawOrder::from_target_string(order, text, true).serialize());
    }

    /// Logs and captures a protocol violation of client `player_index` and drops the client.
    fn drop_malformed(&mut self, player_index: i32, what: &str, frame: i32, data: &[u8]) {
        let origin = self.conn(player_index).map(|c| c.origin.to_string()).unwrap_or_default();
        let bytes = match self.conn(player_index).and_then(|c| c.capture.clone()) {
            Some(before_handshake) => before_handshake,
            None => frame_bytes(frame, data),
        };
        let capture = save_capture(&self.captures_dir(), player_index, &origin, &bytes);
        log_malformed(what, player_index, &origin, frame, data, capture.as_deref());
        if let Some(c) = self.conn_mut(player_index) {
            c.drop_reason = Some(format!("sent {what}"));
        }
        self.drop_client(player_index);
    }

    /// Handles a frame of client `player_index`. Its order frames get an `Ack` when `acknowledge` is set; the ticks
    /// of a WebTransport batch do not, the batch answer acknowledges them.
    fn receive_orders(&mut self, player_index: i32, frame: i32, data: &[u8], acknowledge: bool) {
        let Some((validated, origin, datagrams)) = self
            .conn(player_index)
            .map(|c| (c.validated, c.origin.to_string(), c.datagrams.as_ref().map(|d| d.active)))
        else {
            return;
        };
        self.forensics.received(run_time(self.start), player_index, &origin);
        if let Some(capture) = self.conn_mut(player_index).and_then(|c| c.capture.as_mut())
            && capture.len() < MAX_CAPTURE_BYTES
        {
            capture.extend(frame_bytes(frame, data));
        }
        let mut frame = frame;
        let malformed = if frame != 0 && !validated {
            Some("orders before the handshake")
        } else if frame != 0 && !is_forwardable(player_index, frame, data) {
            Some("order data that does not parse")
        } else if frame != 0 && acknowledge && datagrams == Some(true) {
            Some("stream orders after the switch to datagrams")
        } else {
            None
        };
        if let Some(what) = malformed {
            return self.drop_malformed(player_index, what, frame, data);
        }
        if frame == 0 {
            match rustora_net::compact::from_stream_packet(data).filter(|_| datagrams.is_some()) {
                Some(batch) => self.receive_batch(player_index, batch),
                None => self.interpret_server_orders(player_index, data),
            }
        } else {
            if data.first() != Some(&order_type::SYNC_HASH) {
                frame += self.order_latency;
                if acknowledge {
                    self.dispatch_frame_to_client(player_index, create_ack_frame(frame, 1));
                }
                if let Some(b) = &mut self.order_buffer {
                    b.add_order_timestamp(player_index);
                }
                if let Some(c) = self.conn_mut(player_index) {
                    c.last_orders_frame = frame;
                }
            }
            self.dispatch_orders_to_clients(player_index, frame, data);
        }
        if let Some(save) = &mut self.game_save {
            save.dispatch_orders(player_index, frame, data);
        }
    }

    /// Handles a datagram of a WebTransport client: a batch, or the answer to a ping datagram, which counts like the
    /// answer to a ping on the stream.
    fn receive_datagram(&mut self, player_index: i32, data: &[u8], received_ms: u64) {
        let pong = match rustora_net::compact::ClientDatagram::decode(data) {
            Ok(rustora_net::compact::ClientDatagram::Pong { timestamp, .. }) => timestamp,
            Ok(rustora_net::compact::ClientDatagram::Batch(batch)) => return self.accept_batch(player_index, batch, data),
            Err(e) => return self.drop_malformed(player_index, &format!("a malformed datagram ({e})"), 0, data),
        };
        let history = self
            .conn_mut(player_index)
            .and_then(|c| c.datagrams.as_mut())
            .filter(|d| d.pings_started())
            .map(|d| d.receive_pong(pong, received_ms));
        match history {
            Some(history) => self.receive_ping(player_index, &history),
            None => self.drop_malformed(player_index, "a pong before the handshake", 0, data),
        }
    }

    /// Handles a compact batch of a WebTransport client, from a datagram or the stream: the ticks it has not sent
    /// before become order and sync frames like those of a TCP client. The first batch switches the client's in-game
    /// frames to datagrams; a marker on the stream tells the client which frames went over the stream before.
    fn receive_batch(&mut self, player_index: i32, data: &[u8]) {
        match rustora_net::compact::ClientBatch::decode(data) {
            Ok(batch) => self.accept_batch(player_index, batch, data),
            Err(e) => self.drop_malformed(player_index, &format!("a malformed batch ({e})"), 0, data),
        }
    }

    /// [`Server::receive_batch`] of a decoded batch; `data` is its encoding, for the log of malformed packets.
    fn accept_batch(&mut self, player_index: i32, batch: rustora_net::compact::ClientBatch, data: &[u8]) {
        if !self.is_validated(player_index) {
            return self.drop_malformed(player_index, "a batch before the handshake", 0, data);
        }
        if self.state != ServerState::GameStarted {
            return;
        }
        let latency = self.order_latency;
        let Some(d) = self.conn_mut(player_index).and_then(|c| c.datagrams.as_mut()) else {
            return;
        };
        let marker = (!d.active).then(|| d.marker(latency));
        let ticks = d.accept(batch);
        d.acknowledge(d.last_tick(), Instant::now());
        if let Some(marker) = marker
            && let Some(c) = self.conn(player_index)
        {
            c.try_send_data(create_frame(0, 0, &marker));
        }
        for tick in ticks {
            let invalid = tick.frame <= 0 || tick.syncs.iter().any(|s| s.frame <= 0);
            if invalid {
                return self.drop_malformed(player_index, "a batch with frames before the game", 0, data);
            }
            self.receive_orders(player_index, tick.frame, &tick.order_data(), false);
            for sync in &tick.syncs {
                self.receive_orders(player_index, sync.frame, &sync.data(), false);
            }
        }
    }

    /// The `GameSaveTraitData` server order.
    fn add_game_save_trait_data(&mut self, text: &str, name: &str) {
        let Some(save) = &mut self.game_save else {
            return;
        };
        let parsed = MiniYaml::from_str(text, name, true).ok().and_then(|n| n.into_iter().next());
        if let Some((index, node)) = parsed.and_then(|n| Some((n.key.parse().ok()?, n))) {
            save.add_trait_data(index, node.value);
        }
    }

    fn save_path(&self, name: &str) -> Option<PathBuf> {
        let manifest = &self.game_mod.data.manifest;
        let dir = saves_dir(&self.settings.support_dir, &manifest.id, &manifest.metadata.version);
        Some(dir.join(sanitized_file_name(name)?))
    }

    /// The `CreateGameSave` server order.
    fn create_game_save(&mut self, name: &str) {
        let (Some(save), Some(path)) = (&self.game_save, self.save_path(name)) else {
            return;
        };
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|()| save.save(&path));
        match written {
            Ok(()) => {
                let file_name = path.file_name().map_or(String::new(), |f| f.to_string_lossy().into_owned());
                self.broadcast_order("GameSaved", &file_name);
            }
            Err(e) => log::info!(target: "server", "Failed to save the game: {e}"),
        }
    }

    /// The `LoadGameSave` server order.
    fn load_game_save(&mut self, name: &str) {
        if self.is_independent() || self.state != ServerState::WaitingPlayers {
            return;
        }
        let Some(path) = self.save_path(name) else {
            return;
        };
        let save = match GameSave::read(&path) {
            Ok(s) => s,
            Err(e) => return log::info!(target: "server", "Failed to load the game save: {e}"),
        };
        if let Err(e) = self.apply_game_save(save) {
            log::info!(target: "server", "Failed to load the game save: {e}");
        }
    }

    /// Takes over the lobby state of a save and reassigns the clients: bot ordering is preserved, humans are
    /// assigned first come first served and leftover humans become spectators.
    fn apply_game_save(&mut self, save: GameSave) -> Result<(), String> {
        let uid = save.global_settings.map.clone().ok_or("The save has no map")?;
        let humans = save.slot_clients.values().filter(|c| c.bot.is_none()).count();
        if humans > self.lobby.non_bot_clients().count() {
            return Err(format!("The save needs {humans} human clients"));
        }
        let admin = self
            .lobby
            .clients
            .iter()
            .find(|c| c.is_admin)
            .map(|c| c.index)
            .ok_or("The lobby has no admin")?;
        if self.map.uid != uid {
            self.map = self.game_mod.map_info(&uid)?;
            self.settings.map = Some(uid);
        }
        self.lobby.global_settings = save.global_settings.clone();
        self.lobby.global_settings.map_status = self.map.status;
        self.lobby.slots = save.slots.clone();
        self.lobby.clients.retain(|c| !c.is_bot());
        for c in &mut self.lobby.clients {
            c.slot = None;
        }
        for slot_client in save.slot_clients.values() {
            if slot_client.bot.is_some() {
                let mut bot = Client {
                    index: self.choose_free_player_index(),
                    state: ClientState::NotReady,
                    bot_controller_client_index: admin,
                    ..Default::default()
                };
                slot_client.apply_to(&mut bot);
                self.lobby.clients.push(bot);
            } else if let Some(client) = self.lobby.clients.iter_mut().find(|c| c.slot.is_none() && !c.is_bot()) {
                slot_client.apply_to(client);
            }
        }
        self.game_save = Some(save);
        self.sync_lobby_info();
        self.sync_lobby_clients();
        Ok(())
    }

    fn interpret_server_orders(&mut self, player_index: i32, data: &[u8]) {
        let mut r = Reader::new(data);
        while r.remaining() > 0 {
            match RawOrder::deserialize(&mut r) {
                Ok(Some(o)) => self.interpret_server_order(player_index, &o),
                Ok(None) => {}
                Err(_) => break,
            }
        }
    }

    fn interpret_server_order(&mut self, player_index: i32, o: &RawOrder) {
        let target = o.target_string.as_deref().unwrap_or("");
        let now = run_time(self.start);
        if let Some(c) = self.conn_mut(player_index) {
            c.last_action = now;
            c.idle_warned = false;
        }
        if !self.is_validated(player_index) {
            if o.order_string == "HandshakeResponse" {
                self.validate_client(player_index, target, &o.order_string);
            } else {
                log::info!(target: "server", "Rejected connection; order `{}` is not a `HandshakeResponse`.", o.order_string);
                self.drop_client(player_index);
            }
            return;
        }
        match o.order_string.as_str() {
            "Command" => {
                if !self.interpret_command(target, player_index) {
                    log::info!(target: "server", "Unknown server command: {target}");
                    self.send_fluent_message_to(player_index, "notification-unknown-server-command", &[("command", target.into())]);
                }
            }
            "Chat" if !self.is_multiplayer() || !self.is_player_at_flood_limit(player_index) => {
                self.dispatch_orders_to_clients(player_index, 0, &o.serialize());
            }
            "GameSaveTraitData" => self.add_game_save_trait_data(target, &o.order_string),
            "CreateGameSave" => self.create_game_save(target),
            "LoadGameSave" => self.load_game_save(target),
            extensions::CLIENT_SOFTWARE => self.set_client_software(player_index, target),
            _ => {}
        }
    }

    /// The `ClientSoftware` extension: keeps the software of the client and tells all clients.
    fn set_client_software(&mut self, player_index: i32, software: &str) {
        const MAX_LENGTH: usize = 64;
        let software: String = software.chars().filter(|c| !c.is_control()).take(MAX_LENGTH).collect();
        self.client_software.insert(player_index, software.trim().to_string());
        let text = self.client_software_text();
        self.broadcast_order(extensions::SYNC_CLIENT_SOFTWARE, &text);
    }

    pub(crate) fn client_software_text(&self) -> String {
        let software: Vec<(i32, String)> = self.client_software.iter().map(|(&i, s)| (i, s.clone())).collect();
        extensions::serialize_client_software(&software)
    }

    /// Sends the `LagReport` extension once per second while a game runs.
    fn lag_report_tick(&mut self) {
        const INTERVAL: u64 = 1000;
        let now = run_time(self.start);
        if self.state != ServerState::GameStarted || now.saturating_sub(self.last_lag_report) < INTERVAL {
            return;
        }
        self.last_lag_report = now;
        let lateness = self.order_buffer.as_ref().map(OrderBuffer::lateness).unwrap_or_default();
        let clients = self
            .validated_conn_indices()
            .into_iter()
            .map(|index| extensions::ClientLag {
                index,
                lateness_ms: lateness.iter().find(|l| l.0 == index).map_or(0, |l| l.1) as i32,
                ping_ms: self.latencies.get(&index).copied(),
            })
            .collect();
        let report = extensions::LagReport {
            server_delay_ms: std::mem::take(&mut self.max_packet_delay) as i32,
            clients,
        };
        self.broadcast_order(extensions::LAG_REPORT, &report.serialize());
    }

    /// `SendOrderTo`.
    pub fn send_order_to(&mut self, player_index: i32, order: &str, data: &str) {
        let serialized = RawOrder::from_target_string(order, data, true).serialize();
        self.dispatch_frame_to_client(player_index, create_frame(0, 0, &serialized));
    }

    /// `SendMessage`.
    pub fn send_message(&mut self, text: &str) {
        self.broadcast_order("Message", text);
        self.report(text);
    }

    /// `SendFluentMessage`.
    pub fn send_fluent_message(&mut self, key: &str, args: &[(&str, FluentArg)]) {
        self.broadcast_order("FluentMessage", &serialize_fluent_message(key, args));
        self.report(&format_fluent_message(&self.game_mod.message(key), key, args));
    }

    /// Writes a line that all players see to the server log and, on an independent server, to the console like
    /// `WriteLineWithTimeStamp`.
    fn report(&self, line: &str) {
        log::info!(target: "server", "{line}");
        if self.is_independent() {
            write_line_with_time_stamp(line);
        }
    }

    /// `SendFluentMessageTo`.
    pub fn send_fluent_message_to(&mut self, player_index: i32, key: &str, args: &[(&str, FluentArg)]) {
        self.send_order_to(player_index, "FluentMessage", &serialize_fluent_message(key, args));
    }

    /// How long the server may wait before the next `SyncLatency` is due; a second outside the lobby.
    fn time_to_latency_sync(&self) -> Duration {
        match self.state {
            ServerState::WaitingPlayers => self.next_latency_sync.saturating_duration_since(Instant::now()),
            _ => Duration::from_secs(1),
        }
    }

    /// Sends the `SyncLatency` extension once per second in the lobby, when the server knows a latency.
    fn latency_sync_tick(&mut self) {
        let now = Instant::now();
        if self.state != ServerState::WaitingPlayers || now < self.next_latency_sync {
            return;
        }
        self.next_latency_sync = now + Duration::from_secs(1);
        let latencies: Vec<(i32, i32)> = self
            .lobby
            .clients
            .iter()
            .filter(|c| !c.is_bot())
            .filter_map(|c| Some((c.index, *self.latencies.get(&c.index)?)))
            .collect();
        if !latencies.is_empty() {
            self.broadcast_order(extensions::SYNC_LATENCY, &extensions::serialize_latencies(&latencies));
        }
    }

    /// `ReceivePing`.
    fn receive_ping(&mut self, player_index: i32, history: &[i32]) {
        if history.is_empty() {
            return;
        }
        let latency = history.iter().sum::<i32>() / history.len() as i32;
        self.latencies.insert(player_index, latency);
        let quality = ConnectionQuality::from_latency(latency);
        for c in &mut self.lobby.clients {
            if c.index == player_index || (c.is_bot() && c.bot_controller_client_index == player_index) {
                c.connection_quality = quality;
            }
        }
        if self.ping_updated.elapsed() > Duration::from_secs(5) {
            let nodes: Vec<MiniYamlNode> = self
                .lobby
                .clients
                .iter()
                .map(|c| MiniYamlNode::with_value_str(format!("ConnectionQuality@{}", c.index), c.connection_quality.name()))
                .collect();
            self.broadcast_order("SyncConnectionQuality", &nodes_to_string(&nodes));
            self.ping_updated = Instant::now();
        }
    }

    /// `DropClient`. Does nothing if the connection is already gone.
    pub fn drop_client(&mut self, player_index: i32) {
        if let Some(b) = &mut self.order_buffer {
            b.remove_player(player_index);
        }
        self.client_software.shift_remove(&player_index);
        self.latencies.remove(&player_index);
        let Some(position) = self.conns.iter().position(|c| c.player_index == player_index) else {
            return;
        };
        let mut conn = self.conns.remove(position);
        let reason = conn.drop_reason.clone().unwrap_or_else(|| "dropped by the server".into());
        let (received, sent) = conn.traffic();
        let datagrams = conn.datagrams.as_ref().map_or(String::new(), |d| {
            let t = d.traffic;
            format!(
                ", {} datagrams with {} bytes received, {} datagrams with {} bytes sent",
                t.received, t.received_bytes, t.sent, t.sent_bytes
            )
        });
        log::info!(target: "server",
            "Client {player_index}: Disconnected ({reason}) after {} s, {received} bytes received, {sent} bytes sent{datagrams}.",
            conn.connection_timer() / 1000
        );
        self.forensics.forget(player_index);
        self.message_tracker.remove(&player_index);
        self.pending_authentication.remove(&player_index);
        if conn.validated {
            self.forensics.dropped(run_time(self.start), player_index, &reason);
        }
        let last_orders_frame = conn.last_orders_frame;
        if let Some(client) = self.lobby.client_with_index(player_index).cloned() {
            self.announce_drop(&client);
            self.lobby.clients.retain(|c| c.index != player_index);
            if self.is_independent() && client.is_admin && self.state == ServerState::WaitingPlayers {
                self.lobby
                    .clients
                    .retain(|c| !(c.is_bot() && c.bot_controller_client_index == player_index));
                let next_admin = self.lobby.clients.iter_mut().filter(|c| !c.is_bot()).min_by_key(|c| c.index);
                if let Some(a) = next_admin {
                    a.is_admin = true;
                    let name = a.name.clone().unwrap_or_default();
                    self.send_fluent_message("notification-new-admin", &[("player", (&name).into())]);
                }
            }
            let mut packet = vec![order_type::DISCONNECT];
            packet.extend_from_slice(&player_index.to_le_bytes());
            self.dispatch_server_orders_to_clients(last_orders_frame + 1, &packet);
            let any_validated = self.conns.iter().any(|c| c.validated);
            if !any_validated {
                self.server_empty();
            }
            if any_validated || self.is_independent() {
                self.sync_lobby_clients();
            }
            if !self.is_independent() && client.is_admin {
                self.state = ServerState::ShuttingDown;
            }
        }
        conn.dispose();
    }

    fn announce_drop(&mut self, client: &Client) {
        let name = client.name.clone().unwrap_or_default();
        let player = ("player", FluentArg::from(&name));
        if self.state != ServerState::GameStarted {
            self.send_fluent_message("notification-lobby-disconnected", &[player]);
        } else if client.is_observer() {
            self.send_fluent_message("notification-observer-disconnected", &[player]);
        } else if client.team > 0 {
            let team = ("team", FluentArg::from(client.team as i64));
            self.send_fluent_message("notification-team-player-disconnected", &[player, team]);
        } else {
            self.send_fluent_message("notification-player-disconnected", &[player]);
        }
    }

    /// `SyncLobbyInfo`.
    pub fn sync_lobby_info(&mut self) {
        self.master_server_changed();
        if self.state == ServerState::WaitingPlayers {
            self.broadcast_order("SyncInfo", &self.lobby.serialize());
        }
    }

    /// `SyncLobbyClients`.
    pub fn sync_lobby_clients(&mut self) {
        self.master_server_changed();
        if self.state == ServerState::WaitingPlayers {
            self.broadcast_order("SyncLobbyClients", &self.lobby.serialize_clients());
            self.ping_updated = Instant::now();
        }
    }

    /// `SyncLobbySlots`.
    pub fn sync_lobby_slots(&mut self) {
        self.master_server_changed();
        if self.state == ServerState::WaitingPlayers {
            self.broadcast_order("SyncLobbySlots", &self.lobby.serialize_slots());
        }
    }

    /// `SyncLobbyGlobalSettings`.
    pub fn sync_lobby_global_settings(&mut self) {
        self.master_server_changed();
        if self.state == ServerState::WaitingPlayers {
            self.broadcast_order("SyncLobbyGlobalSettings", &self.lobby.serialize_global_settings());
        }
    }

    /// `StartGame`.
    pub fn start_game(&mut self) {
        let game_started = self.game_mod.message("notification-game-started");
        log::info!(target: "server", "{game_started}");
        write_line_with_time_stamp(&game_started);
        let to_kick: Vec<i32> = self
            .conns
            .iter()
            .filter(|c| {
                !c.validated
                    || self
                        .lobby
                        .client_with_index(c.player_index)
                        .is_none_or(|x| x.state == ClientState::Invalid)
            })
            .map(|c| c.player_index)
            .collect();
        for c in to_kick {
            self.send_order_to(c, "ServerError", "notification-you-were-kicked");
            self.drop_client(c);
        }
        self.lobby.global_settings.game_saves_enabled = !self.is_independent() && self.lobby.non_bot_clients().count() == 1;
        self.create_world_players();
        self.sync_lobby_info();

        let default_speed = self.game_mod.rules.default_speed.clone();
        let speed_name = self.lobby.global_settings.option_str("gamespeed", &default_speed).to_string();
        let speed = self
            .game_mod
            .rules
            .speeds
            .get(&speed_name)
            .or_else(|| self.game_mod.rules.speeds.get(&default_speed))
            .cloned()
            .expect("mod defines the default game speed");
        let players = self.validated_conn_indices();
        self.master_server_changed();
        self.order_buffer = Some(OrderBuffer::start(speed.timestep, players.clone()));
        self.state = ServerState::GameStarted;
        self.accepting.store(false, Ordering::Relaxed);
        if self.is_multiplayer() {
            self.order_latency = speed.order_latency;
        }
        self.datagram_coalescing = Duration::from_millis(speed.timestep.max(1) as u64) * COALESCING_FRAMES;
        if self.game_save.is_none() && self.lobby.global_settings.game_saves_enabled {
            self.game_save = Some(GameSave::default());
        }
        let mut start_game_data = String::new();
        let mut saved_packets = Vec::new();
        let mut first_frame = 1;
        if let Some(save) = &mut self.game_save {
            let map = self.map.clone();
            save.start_game(&self.lobby, |p| map.players.get(p).is_some_and(|r| r.playable));
            if save.last_orders_frame >= 0 {
                start_game_data = nodes_to_string(&[
                    MiniYamlNode::with_value_str("SaveLastOrdersFrame", save.last_orders_frame.to_string()),
                    MiniYamlNode::with_value_str("SaveSyncFrame", save.last_sync_frame.to_string()),
                ]);
                saved_packets = save.parse_orders(&self.lobby).unwrap_or_else(|e| {
                    log::info!(target: "server", "Failed to replay the game save: {e}");
                    Vec::new()
                });
                first_frame += save.last_orders_frame;
            }
        }
        self.broadcast_order("StartGame", &start_game_data);
        for (frame, client, data) in saved_packets {
            let frame_data = create_frame(client, frame, &data);
            for to in &players {
                self.dispatch_frame_to_client(*to, frame_data.clone());
            }
        }

        for from in &players {
            for i in 0..self.order_latency {
                let frame = first_frame + i;
                if let Some(c) = self.conn_mut(*from) {
                    c.last_orders_frame = frame;
                }
                let frame_data = create_frame(*from, frame, &[]);
                for to in &players {
                    self.dispatch_frame_to_client(*to, frame_data.clone());
                }
                if let Some(save) = &mut self.game_save {
                    save.dispatch_orders(*from, frame, &[]);
                }
            }
        }
    }

    /// `PlayerPinger.Tick`.
    fn pinger_tick(&mut self) {
        let now = run_time(self.start);
        if now.saturating_sub(self.last_ping) <= PING_INTERVAL && !self.is_initial_ping {
            return;
        }
        self.is_initial_ping = false;
        self.last_ping = now;
        for player_index in self.validated_conn_indices() {
            let Some(name) = self
                .lobby
                .client_with_index(player_index)
                .map(|c| c.name.clone().unwrap_or_default())
            else {
                self.drop_client(player_index);
                self.send_fluent_message("notification-player-dropped", &[]);
                continue;
            };
            let start = self.start;
            let Some(c) = self.conn_mut(player_index) else {
                continue;
            };
            let silent = c.time_since_last_response(start);
            if silent < CONN_TIMEOUT {
                if !c.timeout_message_shown && silent > PING_INTERVAL * 2 {
                    c.timeout_message_shown = true;
                    self.send_fluent_message("notification-connection-problems", &[("player", (&name).into())]);
                }
            } else {
                self.send_fluent_message("notification-timeout-dropped", &[("player", (&name).into())]);
                self.drop_client(player_index);
            }
        }
        if now.saturating_sub(self.last_conn_report) > CONN_REPORT_INTERVAL {
            self.last_conn_report = now;
            self.report_timeouts();
        }
    }

    /// rustora: warns and then drops the lobby clients that sent no order for [`ServerSettings::idle_timeout`].
    fn idle_tick(&mut self) {
        let timeout = self.settings.idle_timeout;
        if timeout == 0 || !self.is_multiplayer() || self.state != ServerState::WaitingPlayers {
            return;
        }
        let warning = timeout - (timeout / 2).min(60_000);
        let now = run_time(self.start);
        for player_index in self.validated_conn_indices() {
            let Some(c) = self.conn_mut(player_index) else {
                continue;
            };
            let idle = now.saturating_sub(c.last_action);
            if idle >= timeout {
                let name = self
                    .lobby
                    .client_with_index(player_index)
                    .and_then(|c| c.name.clone())
                    .unwrap_or_default();
                log::info!(target: "server", "Dropping {name} after {} seconds without an order.", idle / 1000);
                self.send_order_to(player_index, "ServerError", "notification-you-were-dropped-idle");
                self.drop_client(player_index);
                self.send_fluent_message("notification-idle-dropped", &[("player", (&name).into())]);
            } else if idle >= warning && !c.idle_warned {
                c.idle_warned = true;
                let seconds = ((timeout - idle) / 1000) as i64;
                self.send_fluent_message_to(player_index, "notification-idle-warning", &[("seconds", seconds.into())]);
            }
        }
    }

    fn report_timeouts(&mut self) {
        let start = self.start;
        let mut timeouts: Vec<(u64, i32)> = self
            .conns
            .iter()
            .filter(|c| c.validated)
            .map(|c| (c.time_since_last_response(start), c.player_index))
            .filter(|(t, _)| *t > CONN_REPORT_INTERVAL && *t < CONN_TIMEOUT)
            .collect();
        timeouts.sort_unstable();
        for (silent, player_index) in timeouts {
            if let Some(name) = self.lobby.client_with_index(player_index).and_then(|c| c.name.clone()) {
                let timeout = ((CONN_TIMEOUT - silent) / 1000) as i64;
                self.send_fluent_message(
                    "notification-timeout-dropped-in",
                    &[("player", (&name).into()), ("timeout", timeout.into())],
                );
            }
        }
    }
}

/// `WriteLineWithTimeStamp`: a console line with the local time.
fn write_line_with_time_stamp(line: &str) {
    println!("[{}] {line}", chrono::Local::now().format("%Y-%m-%dT%H:%M:%S"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_orders_and_sync_hashes_are_forwardable() {
        let order = RawOrder::command("x").serialize();
        assert!(is_forwardable(3, 5, &order));
        assert!(is_forwardable(3, 5, &[]));
        let mut sync = vec![order_type::SYNC_HASH];
        sync.extend_from_slice(&[0; 12]);
        assert!(is_forwardable(3, 5, &sync));
        assert!(!is_forwardable(3, 5, &[0xFF; 115]));
        assert!(!is_forwardable(3, 5, &order[..order.len() - 1]));
        assert!(!is_forwardable(0, 5, &[order_type::ACK, 1]));
        assert!(is_forwardable(0, 5, &order));
    }

    #[test]
    fn servers_neither_advertise_nor_forward_ports_by_default() {
        assert!(!ServerSettings::default().advertise_online);
        assert!(!ServerSettings::default().discover_nat_devices);
    }

    #[test]
    fn last_side_standing_wins() {
        let player = |client_index, team| {
            Some(WorldPlayer {
                client_index,
                team,
                undecided: true,
            })
        };
        let mut players = vec![None, player(1, 1), player(2, 1), player(3, 2), None];
        assert!(any_undecided_opponents(&players));
        players[3].as_mut().unwrap().undecided = false;
        assert!(!any_undecided_opponents(&players));
    }

    #[test]
    fn players_without_a_team_are_opponents() {
        let player = |client_index| {
            Some(WorldPlayer {
                client_index,
                team: 0,
                undecided: true,
            })
        };
        assert!(any_undecided_opponents(&[player(1), player(2)]));
        assert!(!any_undecided_opponents(&[player(1)]));
    }

    #[test]
    fn frame_layout() {
        assert_eq!(create_frame(2, 3, &[9]), [5, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 9]);
        assert_eq!(create_ack_frame(7, 1), [6, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, order_type::ACK, 1]);
        assert_eq!(create_tick_scale_frame(1.0).len(), 17);
    }

    #[test]
    fn fluent_message_layout() {
        let text = serialize_fluent_message("notification-joined", &[("player", "Bob".into()), ("team", 2i64.into())]);
        let nodes = MiniYaml::from_str(&text, "test", true).unwrap();
        assert_eq!(nodes[0].key, "FluentMessage");
        assert!(text.contains("\tKey: notification-joined"));
        assert!(text.contains("\t\tArgument@1:\n\t\t\tKey: team\n\t\t\tValue: 2\n\t\t\tType: Number"));
    }

    #[test]
    fn fluent_messages_are_formatted_for_the_log() {
        let args = [("player", "Bob".into()), ("team", 2i64.into())];
        let template = "{ $player } (Team {$team}) has disconnected. { $unknown }";
        assert_eq!(
            format_fluent_message(template, "notification-team-player-disconnected", &args),
            "Bob (Team 2) has disconnected. { $unknown }"
        );
        assert_eq!(format_fluent_message("key", "key", &args), "key player=Bob team=2");
    }

    #[test]
    fn player_names_are_sanitized() {
        assert_eq!(sanitized_player_name("a#b@c"), "abc");
        assert_eq!(sanitized_player_name("Open"), DEFAULT_PLAYER_NAME);
        assert_eq!(sanitized_player_name("12345678901234567890").len(), 16);
    }

    #[test]
    fn ipv6_addresses_are_not_anonymized() {
        assert_eq!(anonymize_ip("10.1.2.3".parse().unwrap()).as_deref(), Some("10.1.2.*"));
        assert_eq!(anonymize_ip("::1".parse().unwrap()), None);
    }
}
