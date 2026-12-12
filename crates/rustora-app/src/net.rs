// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The network side of the lobby: the single player server thread, the multiplayer server process, the connection
//! and the orders of `UnitOrders.ProcessOrder` that matter before a game starts.

use rustora_core::hash::HashMap;
use std::cell::RefCell;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, OnceLock};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;
use web_time::Instant;

use crate::single_player::SinglePlayerHost;
#[cfg(not(target_arch = "wasm32"))]
use crate::single_player::StartedServer;
use chrono::Timelike;
use rustora_client::game_information::timestamped_filename;
use rustora_client::local_profile::LocalPlayerProfile;
use rustora_client::map_cache::MapCache;
use rustora_client::skirmish_file;
use rustora_core::fieldloader::Color;
use rustora_core::miniyaml::{MiniYaml, MiniYamlNode};
use rustora_engine::order_manager::{Connection, Incoming};
use rustora_engine::player::WinState;
use rustora_engine::world::World;
use rustora_game::lobby_rules::{MapInfo, ModLobbyRules};
use rustora_game::map::MapPackage;
use rustora_game::moddata::ModData;
use rustora_launch::net_client::{JoinOptions, NetworkConnection, handshake_response};
use rustora_net::extensions;
use rustora_net::lobby_setup::InitialLobby;
use rustora_net::order::RawOrder;
use rustora_net::session::{ClientState, ConnectionQuality, Session};
use rustora_server_core::server::{ServerSettings, ServerType};
use rustora_ui::fluent::{MessageArg, Messages};
use rustora_ui::logic::color_picker::ColorRules;
use rustora_ui::logic::{ColorRulesLookup, LobbyRulesLookup};
use rustora_ui::net::{
    ConnectionState, IDLE_TIMEOUT, IDLE_WARNING, IdleStep, JoinTarget, LobbyFaction, LobbyOption, LobbyRules, Net, NetState,
    TextNotification, TextNotificationPool,
};

/// How long a join of a server this client started waits for the server to accept players.
#[cfg(not(target_arch = "wasm32"))]
const LOCAL_CONNECT_PATIENCE: Duration = Duration::from_secs(60);
/// The start of the line in which `rustora-server` announces its port.
const LISTENING_ON_PORT: &str = "Listening on port ";
/// `UnitOrders.ChatMessageMaxLength`.
const CHAT_MESSAGE_MAX_LENGTH: usize = 2500;
const JOINED: &str = "notification-joined";
/// The server name of `Game.CreateLocalServer`.
const LOCAL_GAME_NAME: &str = "Skirmish Game";
const LEFT: &str = "notification-lobby-disconnected";
/// The orders that bring a change of the lobby, `INotifySyncLobbyInfo.LobbyInfoSynced` on the server.
const LOBBY_SYNC_ORDERS: [&str; 4] = ["SyncInfo", "SyncLobbyClients", "SyncLobbySlots", "SyncLobbyGlobalSettings"];

/// The port of a started server, set once the server announced that it accepts players.
type AnnouncedPort = Arc<OnceLock<u16>>;

/// Starts the `rustora-server` binary next to this executable as a dependent multiplayer server with `args`. It exits
/// after the game it serves, or when the client process is gone, because its standard input closes then. The port
/// is set when the server announces it.
fn spawn_server(engine: &Path, support: &str, args: &[&str]) -> Option<(Child, AnnouncedPort)> {
    let exe = std::env::current_exe()
        .ok()?
        .with_file_name(format!("rustora-server{}", std::env::consts::EXE_SUFFIX));
    let mut command = Command::new(&exe);
    command
        .arg("--engine-dir")
        .arg(engine)
        .args(["--support-dir", support, "--dependent"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NO_WINDOW`: the console program gets no console window of its own next to the game.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let result = command.spawn();
    let mut child = result
        .inspect_err(|e| log::error!("Starting the server {} failed: {e}", exe.display()))
        .ok()?;
    let port = AnnouncedPort::default();
    let stdout = child.stdout.take()?;
    let announced = port.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(p) = line.strip_prefix(LISTENING_ON_PORT).and_then(|p| p.trim().parse().ok()) {
                let _ = announced.set(p);
            }
        }
    });
    Some((child, port))
}

/// The lobby rules of the mod of the client and of the maps in its map cache, loaded on first use.
#[derive(Clone)]
pub struct LobbyData {
    mod_data: Rc<ModData>,
    maps: Rc<RefCell<MapCache>>,
    rules: Rc<RefCell<Option<Rc<ModLobbyRules>>>>,
    infos: Rc<RefCell<HashMap<String, Rc<MapInfo>>>>,
}

impl LobbyData {
    pub fn new(mod_data: Rc<ModData>, maps: Rc<RefCell<MapCache>>) -> LobbyData {
        LobbyData {
            mod_data,
            maps,
            rules: Rc::default(),
            infos: Rc::default(),
        }
    }

    fn rules(&self) -> Option<Rc<ModLobbyRules>> {
        let mut rules = self.rules.borrow_mut();
        if rules.is_none() {
            *rules = ModLobbyRules::load(&self.mod_data)
                .map(Rc::new)
                .map_err(|e| log::error!("{e}"))
                .ok();
        }
        rules.clone()
    }

    fn map_info(&self, uid: &str) -> Option<Rc<MapInfo>> {
        if let Some(info) = self.infos.borrow().get(uid) {
            return Some(info.clone());
        }
        let rules = self.rules()?;
        let preview = self.maps.borrow().get(uid)?;
        let package = preview.open_package(&self.mod_data.file_system)?;
        let map = MapPackage::load(package.clone()).map_err(|e| log::warn!("{e}")).ok()?;
        let info = Rc::new(rules.map_info(&self.mod_data, &package, &map).map_err(|e| log::warn!("{e}")).ok()?);
        self.infos.borrow_mut().insert(uid.to_string(), info.clone());
        Some(info)
    }
}

/// The color rules of the mod, read once.
pub fn color_rules_lookup(lobby: LobbyData) -> ColorRulesLookup {
    let cached: RefCell<Option<Rc<ColorRules>>> = RefCell::default();
    Rc::new(move || {
        if cached.borrow().is_none() {
            let rules = lobby.rules()?;
            let (picker, terrain_colors) = rules.default_color_rules(&lobby.mod_data).map_err(|e| log::error!("{e}")).ok()?;
            *cached.borrow_mut() = Some(Rc::new(ColorRules { picker, terrain_colors }));
        }
        cached.borrow().clone()
    })
}

/// The rules of maps for the lobby, read the way the server reads them.
pub fn lobby_rules_lookup(lobby: LobbyData) -> LobbyRulesLookup {
    Rc::new(move |uid| {
        let info = lobby.map_info(uid)?;
        Some(Rc::new(LobbyRules {
            options: info
                .options
                .iter()
                .map(|o| LobbyOption {
                    id: o.id.clone(),
                    name: o.name.clone(),
                    description: o.description.clone(),
                    values: o.values.clone(),
                    default_value: o.default_value.clone(),
                    is_locked: o.is_locked,
                    is_visible: o.is_visible,
                    display_order: o.display_order,
                    is_boolean: o.is_boolean,
                })
                .collect(),
            mission: info.mission.as_ref().map(|m| rustora_ui::net::MissionInfo {
                briefing: m.briefing.clone(),
                briefing_video: m.briefing_video.clone(),
                background_video: m.background_video.clone(),
                start_video: m.start_video.clone(),
            }),
            bots: info.bots.iter().map(|b| (b.bot_type.clone(), b.name.clone())).collect(),
            factions: info
                .factions
                .iter()
                .map(|f| {
                    (
                        f.internal_name.clone(),
                        LobbyFaction {
                            selectable: f.selectable,
                            name: f.name.clone(),
                            description: f.description.clone(),
                            side: f.side.clone(),
                        },
                    )
                })
                .collect(),
        }))
    })
}

/// The connection and the servers of the client, in place of `Game.OrderManager` before a game starts.
pub struct NetClient {
    engine: PathBuf,
    support: String,
    mod_id: String,
    pub net: Net,
    /// The announced port of the multiplayer server this client started, which may still be loading when the client
    /// joins it.
    started_port: Option<AnnouncedPort>,
    /// The port of the server of `create_server`.
    created_port: Option<u16>,
    /// The multiplayer server process this client started.
    server: Option<Child>,
    single_player: SinglePlayerHost,
    /// The single player server of the last `start_single_player`.
    #[cfg(not(target_arch = "wasm32"))]
    single_player_server: Option<Arc<StartedServer>>,
    /// The skirmish file that each lobby change of the single player server is saved to.
    skirmish_file: Option<PathBuf>,
    /// The outcome of the connection attempt.
    connecting: Option<Receiver<Result<NetworkConnection, String>>>,
    connection: Option<NetworkConnection>,
    /// The orders of `Game.CreateAndStartLocalServer`, sent once the first lobby information arrived.
    setup_orders: Vec<RawOrder>,
    /// The `SaveLastOrdersFrame` and `SaveSyncFrame` of the `StartGame` order of a game save.
    game_save_frames: Option<(i32, i32)>,
    /// When `pump` last ran with a connection, to log gaps.
    last_pump: Option<Instant>,
    /// `Game.LocalPlayerProfile`, which signs the handshake.
    local_profile: Arc<LocalPlayerProfile>,
}

/// Ends the servers with the client, so the single player server thread can end too.
impl Drop for NetClient {
    fn drop(&mut self) {
        self.replace_server(None);
        self.stop_single_player_server();
    }
}

impl NetClient {
    /// Also starts the single player server thread, which loads the mod `mod_id` in the background.
    pub fn new(engine: &Path, support: &str, mod_id: &str, net: Net, local_profile: Arc<LocalPlayerProfile>) -> NetClient {
        NetClient {
            engine: engine.to_path_buf(),
            support: support.to_string(),
            mod_id: mod_id.to_string(),
            net,
            started_port: None,
            created_port: None,
            server: None,
            single_player: SinglePlayerHost::start(engine, support, mod_id),
            #[cfg(not(target_arch = "wasm32"))]
            single_player_server: None,
            skirmish_file: None,
            connecting: None,
            connection: None,
            setup_orders: Vec::new(),
            game_save_frames: None,
            last_pump: None,
            local_profile,
        }
    }

    /// `Game.CreateServer`, as a separate server process.
    /// `map_packages` are the package paths of `map`, which spares the server a scan of the map folders.
    pub fn create_server(
        &mut self,
        name: String,
        port: u16,
        password: String,
        advertise_online: bool,
        map: String,
        map_packages: Vec<String>,
    ) {
        self.stop_single_player_server();
        self.created_port = Some(port);
        let port = port.to_string();
        let mut args = vec!["--name", &name, "--port", &port, "--password", &password, "--map", &map];
        for path in &map_packages {
            args.extend(["--map-package", path]);
        }
        if advertise_online {
            args.push("--advertise-online");
        }
        self.replace_server(spawn_server(&self.engine, &self.support, &args));
    }

    /// `Game.CreateLocalServer`: starts the single player server for `map`. A skirmish restores the setup of the
    /// skirmish file, and each lobby change is saved to it.
    pub fn start_single_player(&mut self, map: String, skirmish: bool) {
        self.replace_server(None);
        self.stop_single_player_server();
        let file = skirmish_file::path(Path::new(&self.support), &self.mod_id);
        let initial_lobby = if skirmish {
            InitialLobby::Skirmish(skirmish_file::read(&file))
        } else {
            InitialLobby::Plain
        };
        self.skirmish_file = skirmish.then_some(file);
        let settings = ServerSettings {
            server_type: ServerType::SinglePlayer,
            name: LOCAL_GAME_NAME.to_string(),
            map: Some(map),
            advertise_online: false,
            support_dir: PathBuf::from(&self.support),
            initial_lobby,
            ..Default::default()
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.single_player_server = Some(self.single_player.start_server(settings));
        }
        #[cfg(target_arch = "wasm32")]
        if let Err(e) = self.single_player.start_server(settings) {
            log::error!(target: "server", "The single player server failed: {e}");
        }
    }

    fn stop_single_player_server(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(server) = self.single_player_server.take() {
            server.shutdown();
        }
        #[cfg(target_arch = "wasm32")]
        self.single_player.shutdown();
        self.skirmish_file = None;
    }

    /// Steps the single player server of the browser, which has no thread of its own; native builds run it on one.
    pub fn step_single_player(&mut self) {
        #[cfg(target_arch = "wasm32")]
        self.single_player.step();
    }

    /// Stops the server process this client started last, if it still runs, and keeps `server` in its place.
    fn replace_server(&mut self, server: Option<(Child, AnnouncedPort)>) {
        let (server, port) = server.unzip();
        self.started_port = port;
        if let Some(mut old) = std::mem::replace(&mut self.server, server) {
            let _ = old.kill();
            let _ = old.wait();
        }
    }

    /// Sets the orders that the next connection sends when its lobby information is ready.
    pub fn set_setup_orders(&mut self, orders: Vec<RawOrder>) {
        self.setup_orders = orders;
    }

    /// The game save frames of the last `StartGame` order, if it started a game save.
    pub fn take_game_save_frames(&mut self) -> Option<(i32, i32)> {
        self.game_save_frames.take()
    }

    /// `Game.JoinServer`.
    pub fn join(&mut self, target: &JoinTarget, password: &str) {
        self.connection = None;
        let mut net = self.net.borrow_mut();
        *net = NetState {
            target: target.clone(),
            password: password.to_string(),
            connection_state: ConnectionState::Connecting,
            notifications: std::mem::take(&mut net.notifications),
            banned_names: if net.target == *target {
                std::mem::take(&mut net.banned_names)
            } else {
                Default::default()
            },
            revision: net.revision + 1,
            ..Default::default()
        };
        let (send, receive) = channel();
        match target {
            #[cfg(target_arch = "wasm32")]
            JoinTarget::SinglePlayer => {
                let connection = self
                    .single_player
                    .connect()
                    .and_then(|pipe| NetworkConnection::from_polled_stream(Box::new(pipe)));
                let _ = send.send(connection);
            }
            #[cfg(not(target_arch = "wasm32"))]
            JoinTarget::SinglePlayer => {
                let server = self.single_player_server.clone();
                std::thread::spawn(move || {
                    let result = server
                        .ok_or_else(|| "no single player server".to_string())
                        .and_then(|s| s.wait(LOCAL_CONNECT_PATIENCE))
                        .and_then(|connector| connector.connect().ok_or_else(|| "the server is gone".to_string()))
                        .and_then(|pipe| NetworkConnection::from_stream(Box::new(pipe)));
                    let _ = send.send(result);
                });
            }
            #[cfg(target_arch = "wasm32")]
            JoinTarget::Address(address) => {
                self.skirmish_file = None;
                NetworkConnection::connect_web(address, Box::new(move |result| drop(send.send(result))));
            }
            #[cfg(not(target_arch = "wasm32"))]
            JoinTarget::Address(address) => {
                self.skirmish_file = None;
                let created = self
                    .created_port
                    .is_some_and(|port| address.rsplit_once(':').is_some_and(|(_, p)| p == port.to_string()));
                let started_port = self.started_port.clone().filter(|_| created);
                let address = address.clone();
                std::thread::spawn(move || {
                    let start = Instant::now();
                    if let Some(port) = started_port {
                        while port.get().is_none() {
                            if start.elapsed() > LOCAL_CONNECT_PATIENCE {
                                let _ = send.send(Err("the server did not start".to_string()));
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    let result = loop {
                        let result = NetworkConnection::connect(&address);
                        if result.is_ok() || !created || start.elapsed() > LOCAL_CONNECT_PATIENCE {
                            break result;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    };
                    let _ = send.send(result);
                });
            }
        }
        self.connecting = Some(receive);
    }

    /// `Game.Disconnect`. A server this client started ends when its host is gone.
    pub fn disconnect(&mut self) {
        self.connection = None;
        self.connecting = None;
        self.stop_single_player_server();
        self.started_port = None;
        self.created_port = None;
        self.setup_orders.clear();
        let mut net = self.net.borrow_mut();
        net.connection_state = ConnectionState::NotConnected;
        net.session = Session::default();
        net.outgoing.clear();
        net.notifications.clear();
        net.muted_players.clear();
        net.kick_vote_target = None;
    }

    /// The idle timeout of a multiplayer lobby: reports user activity to the server, warns the user after
    /// [`IDLE_WARNING`] without input and leaves the server after [`IDLE_TIMEOUT`]. A rustora server sends its own
    /// warning. Returns true when it left.
    fn idle_check(&mut self, messages: &Messages, run_time: i64) -> bool {
        let mut net = self.net.borrow_mut();
        if net.target == JoinTarget::SinglePlayer || net.local_client().is_none() {
            return false;
        }
        if net.take_activity_report(run_time) {
            net.outgoing.push(RawOrder::from_target_string(extensions::CLIENT_ACTIVE, "", true));
        }
        match net.idle_step(run_time) {
            IdleStep::Nothing => false,
            IdleStep::Warn if net.server_is_rustora() => false,
            IdleStep::Warn => {
                let seconds = MessageArg::Number((IDLE_TIMEOUT - IDLE_WARNING) / 1000);
                let text = messages.get_with("notification-idle-warning", &[("seconds", seconds)]);
                let prefix = Some("Battlefield Control".to_string());
                net.notifications
                    .push(notification(TextNotificationPool::System, prefix, text, None));
                false
            }
            IdleStep::Disconnect => {
                log::info!("Leaving the server after {} minutes without input.", IDLE_TIMEOUT / 60_000);
                net.server_error = Some("notification-you-were-dropped-idle".to_string());
                drop(net);
                self.disconnect();
                true
            }
        }
    }

    /// Takes the connection and the final session when `StartGame` arrived.
    pub fn take_connection(&mut self) -> Option<NetworkConnection> {
        self.last_pump = None;
        self.connection.take()
    }

    /// Receives and sends. Returns true if the game starts.
    pub fn pump(&mut self, mod_data: &ModData, messages: &Messages, run_time: i64, name: &str, color: Color) -> bool {
        if let Some(receive) = &self.connecting {
            match receive.try_recv() {
                Ok(Ok(mut connection)) => {
                    let manifest = &mod_data.manifest;
                    let directory =
                        rustora_core::own_files::replays_dir(Path::new(&self.support), &manifest.id, &manifest.metadata.version);
                    connection.start_recording(directory, timestamped_filename(&manifest.id, ""));
                    let mut net = self.net.borrow_mut();
                    net.local_client_id = connection.local_client_id();
                    net.asset_endpoint = connection.asset_endpoint().cloned();
                    net.connection_state = ConnectionState::Connected;
                    net.user_acted(run_time);
                    self.connection = Some(connection);
                    self.connecting = None;
                }
                Ok(Err(e)) => {
                    let mut net = self.net.borrow_mut();
                    net.connection_state = ConnectionState::NotConnected;
                    net.error_message = Some(e);
                    self.connecting = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.connecting = None,
            }
        }
        if self.connection.is_some() && self.idle_check(messages, run_time) {
            return false;
        }
        let Some(connection) = &mut self.connection else {
            self.last_pump = None;
            return false;
        };
        let now = Instant::now();
        if let Some(gap) = self.last_pump.map(|t| now.duration_since(t))
            && gap > rustora_launch::net_client::DIAGNOSTIC_GAP
        {
            log::warn!(target: "client", "The client processed no network packets for {:.1} s.", gap.as_secs_f64());
        }
        self.last_pump = Some(now);
        let mut started = false;
        let mut lobby_changed = false;
        while let Some(incoming) = connection.next_incoming() {
            if let Incoming::Immediate { client_id, orders } = incoming {
                for order in &orders.orders {
                    lobby_changed |= LOBBY_SYNC_ORDERS.contains(&order.order_string.as_str());
                    let mut net = self.net.borrow_mut();
                    match process_order(
                        mod_data,
                        messages,
                        connection,
                        &mut net,
                        client_id,
                        order,
                        run_time,
                        name,
                        color,
                        &self.local_profile,
                    ) {
                        Ok(true) => {
                            started = true;
                            self.game_save_frames = rustora_launch::net_client::parse_game_save_frames(order);
                        }
                        Ok(false) => {}
                        Err(e) => net.error_message = Some(e),
                    }
                }
            }
            if started {
                return true;
            }
        }
        if lobby_changed && let Some(file) = &self.skirmish_file {
            skirmish_file::write(file, &self.net.borrow().session);
        }
        {
            let mut net = self.net.borrow_mut();
            if !net.software_announced && net.local_client().is_some() {
                net.software_announced = true;
                let order = RawOrder::from_target_string(extensions::CLIENT_SOFTWARE, &extensions::own_software(), true);
                net.outgoing.push(order);
            }
        }
        if !self.setup_orders.is_empty() {
            let mut net = self.net.borrow_mut();
            if net.local_client().is_some() {
                net.outgoing.extend(std::mem::take(&mut self.setup_orders));
            }
        }
        let outgoing = std::mem::take(&mut self.net.borrow_mut().outgoing);
        if !outgoing.is_empty() {
            connection.send_immediate(outgoing);
        }
        if !connection.is_connected() {
            self.net.borrow_mut().connection_state = ConnectionState::NotConnected;
            self.connection = None;
        }
        false
    }
}

fn notification(pool: TextNotificationPool, prefix: Option<String>, text: String, prefix_color: Option<Color>) -> TextNotification {
    let now = chrono::Local::now();
    TextNotification {
        pool,
        client_id: rustora_ui::net::SYSTEM_CLIENT_ID,
        prefix,
        text,
        prefix_color,
        text_color: None,
        time: (now.hour(), now.minute()),
    }
}

/// Port of `FluentMessage` for each node of a `FluentMessage` order.
fn fluent_notifications(messages: &Messages, text: &str, order_name: &str) -> Vec<TextNotification> {
    let nodes = MiniYaml::from_str(text, order_name, true).unwrap_or_default();
    nodes
        .iter()
        .map(|node| {
            let field = |n: &MiniYamlNode, key: &str| n.value.nodes.iter().find(|f| f.key == key).map(|f| f.value.value_str().to_string());
            let key = field(node, "Key").unwrap_or_default();
            let arguments: Vec<(String, String, bool)> = node
                .value
                .nodes
                .iter()
                .find(|n| n.key == "Arguments")
                .map_or(&[][..], |n| n.value.nodes.as_slice())
                .iter()
                .map(|a| {
                    (
                        field(a, "Key").unwrap_or_default(),
                        field(a, "Value").unwrap_or_default(),
                        field(a, "Type").as_deref() == Some("Number"),
                    )
                })
                .collect();
            let args: Vec<(&str, MessageArg)> = arguments
                .iter()
                .map(|(k, v, number)| {
                    let value = match (number, v.parse()) {
                        (true, Ok(n)) => MessageArg::Number(n),
                        _ => MessageArg::Text(v),
                    };
                    (k.as_str(), value)
                })
                .collect();
            let pool = match key.as_str() {
                JOINED => TextNotificationPool::Join,
                LEFT => TextNotificationPool::Leave,
                _ => TextNotificationPool::System,
            };
            notification(pool, Some("Battlefield Control".to_string()), messages.get_with(&key, &args), None)
        })
        .collect()
}

/// What the chat of a running game needs to know about the world.
pub struct ChatWorld {
    pub is_replay: bool,
    /// The win state of the playable player of each client.
    pub player_states: HashMap<i32, WinState>,
    /// The win state of `World.LocalPlayer`, if the local client plays.
    pub local_player_state: Option<WinState>,
}

impl ChatWorld {
    pub fn of(world: &World) -> ChatWorld {
        ChatWorld {
            is_replay: world.is_replay(),
            player_states: world
                .players()
                .iter()
                .filter(|p| p.playable)
                .map(|p| (p.client_index, p.win_state.get()))
                .collect(),
            local_player_state: world.sound.local_player().map(|p| p.win_state.get()),
        }
    }
}

/// The chat part of `UnitOrders.ProcessOrder`. A team message shows as "[Team]" to the own team and as "[Team <n>]"
/// to everyone who watches: in a replay, like C#, and also to spectators and defeated players, who see no team
/// messages in C#.
fn chat_notification(net: &NetState, world: Option<&ChatWorld>, client_id: i32, order: &RawOrder) -> Option<TextNotification> {
    let client = net.session.client_with_index(client_id)?;
    let local = net.local_client();
    let message: String = order
        .target_string
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(CHAT_MESSAGE_MAX_LENGTH)
        .collect();
    let name = client.name.clone().unwrap_or_default();
    let prefix = if order.extra_data == 0 {
        let dead = world.is_some_and(|w| w.player_states.get(&client.index) == Some(&WinState::Lost));
        let mut suffix = if client.is_observer() {
            " (Spectator)".to_string()
        } else if dead {
            " (Dead)".to_string()
        } else {
            String::new()
        };
        if local.is_some_and(|l| l.index != client.index && client.team > 0 && client.team == l.team) {
            suffix += " (Ally)";
        }
        format!("{name}{suffix}")
    } else if let Some(world) = world {
        let player_state = world.player_states.get(&client.index).copied();
        let watching =
            world.is_replay || local.is_some_and(|l| l.is_observer()) || world.local_player_state.is_some_and(|s| s != WinState::Undefined);
        if order.extra_data == u32::MAX {
            if !watching || !(client.is_observer() || player_state.is_some_and(|s| s != WinState::Undefined)) {
                return None;
            }
            format!("[Spectators] {name}")
        } else {
            let valid = client.team as u32 == order.extra_data && player_state == Some(WinState::Undefined);
            let same_team =
                local.is_some_and(|l| l.team as u32 == order.extra_data) && world.local_player_state == Some(WinState::Undefined);
            if !valid {
                return None;
            }
            if same_team {
                format!("[Team] {name}")
            } else if watching {
                format!("[Team {}] {name}", order.extra_data)
            } else {
                return None;
            }
        }
    } else {
        if local.is_none_or(|l| l.team != client.team) {
            return None;
        }
        let tag = if order.extra_data == u32::MAX { "[Spectators] " } else { "[Team] " };
        format!("{tag}{name}")
    };
    let mut line = notification(TextNotificationPool::Chat, Some(prefix), message, Some(client.color));
    line.client_id = client_id;
    Some(line)
}

/// Applies an immediate order of the lobby. Returns true on `StartGame`.
#[allow(clippy::too_many_arguments)]
fn process_order(
    mod_data: &ModData,
    messages: &Messages,
    connection: &mut NetworkConnection,
    net: &mut NetState,
    client_id: i32,
    order: &RawOrder,
    run_time: i64,
    name: &str,
    color: Color,
    local_profile: &Arc<LocalPlayerProfile>,
) -> Result<bool, String> {
    if client_id == 0 {
        match order.order_string.as_str() {
            "HandshakeRequest" => {
                let options = JoinOptions {
                    name: name.to_string(),
                    color,
                    password: net.password.clone(),
                    local_profile: Some(local_profile.clone()),
                    ..Default::default()
                };
                let text = order.target_string.as_deref().unwrap_or("");
                connection.send_immediate(vec![handshake_response(mod_data, text, &options)?]);
                return Ok(false);
            }
            "StartGame" => return Ok(true),
            _ => {}
        }
    }
    process_client_order(messages, net, None, client_id, order, run_time)?;
    Ok(false)
}

/// The orders of `UnitOrders.ProcessOrder` that concern the user interface, in the lobby and in the game.
pub fn process_client_order(
    messages: &Messages,
    net: &mut NetState,
    world: Option<&ChatWorld>,
    client_id: i32,
    order: &RawOrder,
    run_time: i64,
) -> Result<(), String> {
    let text = order.target_string.as_deref().unwrap_or("");
    let parse = |t: &str| Session::deserialize(t, &order.order_string).map_err(|e| e.to_string());
    match order.order_string.as_str() {
        "Chat" => {
            if !net.muted_players.contains(&client_id)
                && let Some(line) = chat_notification(net, world, client_id, order)
            {
                net.notifications.push(line);
            }
            return Ok(());
        }
        "Disconnected" => {
            if let Some(c) = net.session.clients.iter_mut().find(|c| c.index == client_id) {
                c.state = ClientState::Disconnected;
            }
            return Ok(());
        }
        _ if client_id != 0 => return Ok(()),
        "StartKickVote" => {
            net.kick_vote_target = Some(order.extra_data as i32);
            return Ok(());
        }
        "EndKickVote" => {
            if net.kick_vote_target == Some(order.extra_data as i32) {
                net.kick_vote_target = None;
            }
            return Ok(());
        }
        "ServerError" => net.server_error = Some(text.to_string()),
        "AuthenticationError" => {
            net.server_error = Some(text.to_string());
            net.authentication_failed = true;
        }
        "SyncInfo" => {
            net.session = parse(text)?;
            net.revision += 1;
            net.enforce_name_bans();
        }
        "SyncLobbyClients" => {
            net.session.clients = parse(text)?.clients;
            net.revision += 1;
            net.enforce_name_bans();
        }
        "SyncLobbySlots" => {
            net.session.slots = parse(text)?.slots;
            net.revision += 1;
        }
        "SyncLobbyGlobalSettings" => {
            net.session.global_settings = parse(text)?.global_settings;
            net.revision += 1;
        }
        "SyncConnectionQuality" => {
            for node in MiniYaml::from_str(text, &order.order_string, true).unwrap_or_default() {
                let index = node.key.strip_prefix("ConnectionQuality@").and_then(|i| i.parse::<i32>().ok());
                let quality = ConnectionQuality::from_name(node.value.value_str());
                if let (Some(index), Some(quality)) = (index, quality)
                    && let Some(c) = net.session.clients.iter_mut().find(|c| c.index == index)
                {
                    c.connection_quality = quality;
                }
            }
        }
        extensions::SYNC_LATENCY => net.latencies = extensions::parse_latencies(text).into_iter().collect(),
        "SyncMapPool" => {
            let uids = text.split(',').map(str::trim).filter(|uid| !uid.is_empty());
            net.server_map_pool = Some(uids.map(str::to_string).collect());
        }
        "SyncClientPings" => {}
        extensions::SYNC_CLIENT_SOFTWARE => {
            net.client_software = extensions::parse_client_software(text).into_iter().collect();
        }
        extensions::LAG_REPORT => {
            if let Some(report) = extensions::LagReport::parse(text) {
                net.latencies = report.clients.iter().filter_map(|c| Some((c.index, c.ping_ms?))).collect();
                net.lag_report = Some((run_time, report));
            }
        }
        "Message" => net.notifications.push(notification(
            TextNotificationPool::System,
            Some("Battlefield Control".to_string()),
            text.to_string(),
            None,
        )),
        "FluentMessage" => net.notifications.extend(fluent_notifications(messages, text, &order.order_string)),
        "DisableChatEntry" => {
            net.chat_disabled_until = if order.extra_data == u32::MAX {
                i64::MAX
            } else {
                run_time + order.extra_data as i64
            };
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustora_net::session::Client;

    fn net_with(local: i32) -> NetState {
        let player = |index, team| Client {
            index,
            team,
            slot: Some(format!("Multi{index}")),
            name: Some(format!("p{index}")),
            ..Default::default()
        };
        let mut net = NetState::default();
        net.session.clients = vec![
            player(1, 1),
            player(2, 1),
            player(3, 2),
            Client {
                index: 4,
                name: Some("spec".to_string()),
                ..Default::default()
            },
        ];
        net.local_client_id = local;
        net
    }

    fn world(is_replay: bool, local_player_state: Option<WinState>) -> ChatWorld {
        ChatWorld {
            is_replay,
            player_states: [1, 2, 3].into_iter().map(|c| (c, WinState::Undefined)).collect(),
            local_player_state,
        }
    }

    fn team_chat_prefix(net: &NetState, world: &ChatWorld) -> Option<String> {
        let order = RawOrder {
            extra_data: 2,
            ..RawOrder::from_target_string("Chat", "hi", true)
        };
        chat_notification(net, Some(world), 3, &order).and_then(|n| n.prefix)
    }

    #[test]
    fn the_map_pool_of_the_server_is_kept_for_the_map_chooser() {
        let mut net = net_with(1);
        let order = RawOrder::from_target_string("SyncMapPool", "a1, b2,c3", true);
        struct NoFiles;
        impl rustora_fs::ReadFs for NoFiles {
            fn try_open(&self, _filename: &str) -> Option<Vec<u8>> {
                None
            }
            fn exists(&self, _filename: &str) -> bool {
                false
            }
        }
        process_client_order(&Messages::new(&[], &NoFiles), &mut net, None, 0, &order, 0).unwrap();
        assert_eq!(
            net.server_map_pool,
            Some(vec!["a1".to_string(), "b2".to_string(), "c3".to_string()])
        );
    }

    #[test]
    fn team_chat_shows_the_team_number_to_watchers_only() {
        assert_eq!(team_chat_prefix(&net_with(-1), &world(true, None)).as_deref(), Some("[Team 2] p3"));
        assert_eq!(team_chat_prefix(&net_with(4), &world(false, None)).as_deref(), Some("[Team 2] p3"));
        assert_eq!(
            team_chat_prefix(&net_with(1), &world(false, Some(WinState::Lost))).as_deref(),
            Some("[Team 2] p3")
        );
        assert_eq!(team_chat_prefix(&net_with(1), &world(false, Some(WinState::Undefined))), None);
        let mut ally = net_with(1);
        ally.session.clients[0].team = 2;
        assert_eq!(
            team_chat_prefix(&ally, &world(false, Some(WinState::Undefined))).as_deref(),
            Some("[Team] p3")
        );
    }
}
