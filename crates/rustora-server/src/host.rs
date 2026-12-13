// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The network parts of a multiplayer Server object (`OpenRA.Game/Server/Server.cs`): the TCP listeners, the
//! WebTransport endpoint with its map downloads, asset proxy and relay, NAT, the advertising in the master server, the
//! LAN and IRC, and the profile lookups. The Server object of `rustora-server-core` handles the game.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;
use std::time::Duration;
use web_time::Instant;

use rustora_net::stream::ByteStream;
use rustora_net::webtransport::{self, ServerEndpoint, SessionHandler};
use rustora_server_core::connection::{ClientOrigin, Event, run_time};
use rustora_server_core::datagrams::DatagramState;
use rustora_server_core::mod_info::ServerMod;
use rustora_server_core::server::{LocalConnector, Server, ServerSettings, ServerState, ServerType, WebTransportOffer};

use crate::asset_proxy::AssetProxy;
use crate::map_files;
use crate::master_server::MasterServerPinger;
use crate::nat::PortForward;
use crate::relay::Relay;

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
        let _ = self.events.send(Event::Run(Box::new(move |server| {
            let datagrams = DatagramState::new(id, session.datagrams);
            server.accept_connection(Box::new(session.stream), ClientOrigin::Network(session.remote), Some(datagrams));
        })));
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
            let _ = self.events.send(Event::Run(Box::new(move |server| {
                serve_map_request(server, remote, request, response)
            })));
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

/// Answers a map query or map download of a web client from the maps of the server.
fn serve_map_request(server: &mut Server, remote: SocketAddr, url: String, response: webtransport::AssetResponse) {
    let answer = match rustora_net::assets::map_query_uids(&url) {
        Some(uids) => server.game_mod.map_details(&uids).map(map_files::Answer::Details),
        None => rustora_net::assets::map_download_uid(&url)
            .and_then(|uid| server.game_mod.map_file(uid))
            .map(map_files::Answer::File),
    };
    map_files::serve(remote, url, answer, server.settings.asset_proxy, response);
}

/// Opens the WebTransport endpoint on the UDP port with the number of the TCP port, or hands the sessions of the
/// endpoint `previous` of the last Server object to this one. A server without an endpoint still serves TCP clients.
fn start_web_transport(server: &Server, previous: Option<ServerEndpoint>) -> Option<ServerEndpoint> {
    let (settings, manifest) = (&server.settings, &server.game_mod.data.manifest);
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
        events: server.events_sender(),
        start: server.start_time(),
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

/// A Server object with the network parts of a server process.
pub struct Host {
    pub server: Server,
    accepting: Arc<AtomicBool>,
    listener_threads: Vec<JoinHandle<()>>,
    /// The WebTransport endpoint of a multiplayer server, if it could open its port.
    web_transport: Option<ServerEndpoint>,
    port_forward: Option<PortForward>,
    pinger: MasterServerPinger,
}

impl Host {
    /// Opens the listeners on `settings.listen_port`, where 0 lets the system choose a free port, creates the Server
    /// object and starts its network parts. An independent server hands the WebTransport endpoint `web_transport` of
    /// its last Server object on, see [`Host::take_web_transport`], so that its relay sessions and asset downloads
    /// keep running.
    pub fn new(mut settings: ServerSettings, game_mod: ServerMod, web_transport: Option<ServerEndpoint>) -> Result<Host, String> {
        let is_multiplayer = settings.server_type != ServerType::SinglePlayer;
        let mut listeners = Vec::new();
        if is_multiplayer {
            let mut last_error = None;
            let addresses = [IpAddr::V6(Ipv6Addr::UNSPECIFIED), IpAddr::V4(Ipv4Addr::UNSPECIFIED)];
            let (opened, port) = open_listeners(&addresses, settings.listen_port, &mut last_error);
            if opened.is_empty() {
                return Err(last_error.map_or_else(|| "no listeners".to_string(), |e| e.to_string()));
            }
            settings.listen_port = port;
            listeners = opened;
        }
        let mut server = Server::new(settings, game_mod)?;
        let accepting = Arc::new(AtomicBool::new(true));
        let listener_threads = listeners
            .into_iter()
            .map(|l| {
                let (events, flag) = (server.events_sender(), accepting.clone());
                std::thread::spawn(move || listen_loop(l, events, flag))
            })
            .collect();
        let pinger = MasterServerPinger::start(&mut server.random, is_multiplayer);
        let settings = &server.settings;
        let web_transport = (is_multiplayer && settings.enable_web_transport)
            .then(|| start_web_transport(&server, web_transport))
            .flatten();
        let port_forward = if settings.discover_nat_devices && is_multiplayer {
            PortForward::try_forward(settings.listen_port, settings.nat_port_mapping_lifetime, web_transport.is_some())
                .inspect_err(|e| log::info!(target: "nat", "Port forwarding failed: {e}"))
                .ok()
        } else {
            None
        };
        let mut host = Host {
            server,
            accepting,
            listener_threads,
            web_transport,
            port_forward,
            pinger,
        };
        host.update_offer();
        Ok(host)
    }

    pub fn local_connector(&self) -> LocalConnector {
        self.server.local_connector()
    }

    /// Runs the Server object and its network parts until the game has started and all clients have left.
    pub fn run(&mut self) {
        if self.server.settings.advertise_online {
            self.server.look_up_master_server();
        }
        loop {
            let running = self.server.step(self.server.time_to_work());
            self.tick();
            if !running {
                break;
            }
        }
        self.pinger.shutdown(&self.server);
        if let Some(Err(e)) = self.port_forward.take().map(|p| p.remove()) {
            log::info!(target: "nat", "Port removal failed: {e}");
        }
        self.accepting.store(false, Ordering::Relaxed);
        for t in self.listener_threads.drain(..) {
            let _ = t.join();
        }
        self.server.close();
        if self.server.settings.server_type != ServerType::Independent {
            self.web_transport = None;
        }
    }

    /// The network work after each step of the Server object.
    fn tick(&mut self) {
        self.pinger.tick(&self.server);
        if let Some(forward) = &mut self.port_forward {
            forward.renew_if_due();
        }
        let lookups = std::mem::take(&mut self.server.profile_lookups);
        for lookup in lookups {
            let events = self.server.events_sender();
            std::thread::spawn(move || {
                let profile = rustora_net::web::get(&lookup.url).and_then(|yaml| lookup.check(&yaml));
                let player_index = lookup.player_index;
                let _ = events.send(Event::Authenticated { player_index, profile });
            });
        }
        for query in std::mem::take(&mut self.server.map_queries) {
            let events = self.server.events_sender();
            let folder = self.server.game_mod.user_map_folder();
            let repository = self.server.settings.map_repository.clone().unwrap_or_default();
            std::thread::spawn(move || {
                let package = map_files::download_map(&repository, &query.uid, folder);
                let _ = events.send(Event::Run(Box::new(move |server| server.map_downloaded(query, package))));
            });
        }
        if self.server.state != ServerState::WaitingPlayers {
            self.accepting.store(false, Ordering::Relaxed);
        }
        self.update_offer();
    }

    /// Offers the WebTransport endpoint to TCP clients, with the hash of its current certificate.
    fn update_offer(&mut self) {
        let port = self.server.settings.listen_port;
        self.server.web_transport_offer = self.web_transport.as_ref().map(|e| WebTransportOffer {
            port,
            certificate_hash: e.certificate_hash(),
        });
    }

    /// The WebTransport endpoint of an independent server after [`Host::run`], for the next Server object.
    pub fn take_web_transport(&mut self) -> Option<ServerEndpoint> {
        self.web_transport.take()
    }
}
