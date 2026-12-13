// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The rustora game server, the counterpart of `OpenRA.Server`. It reads the RA mod from the OpenRA engine directory,
//! by default the one the client finds too, and it uses the support directory of OpenRA by default.
//! By default it is independent: it runs on its own and starts a new Server object after each game, like a C#
//! dedicated server. `--dependent` makes it the multiplayer server that a client starts for its game, like
//! `Game.CreateServer`: it serves one game, and it exits when its standard input closes, which happens when the
//! client is gone. Single player servers run inside the client.
//! Each `--map-package` names the package path of a map that the server needs first, like the `--map` map, so the
//! server finds it without scanning the map folders.
//! The port is 443 by default, which needs the right to bind it. With `--port 0` the system chooses a free port. The server prints `Listening on port <port>` once it accepts
//! players.
//! Usage: `rustora-server [--engine-dir <dir>] [--support-dir <dir>] [--mod ra] [--map <uid or file>] [--map-package <path>] [--port 443]
//! [--name <text>] [--password <text>] [--seed <int>] [--dependent]
//! [--enable-singleplayer] [--enable-sync-reports] [--disable-geoip] [--advertise-online] [--discover-nat-devices]
//! [--require-authentication] [--profile-whitelist <id,id>] [--profile-blacklist <id,id>]
//! [--player-profile-url <url>] [--server-advertise-url <url>] [--idle-timeout <seconds>] [--dummy-player]`.
//! `--idle-timeout` drops lobby clients that sent no order for this long, 1800 seconds by default, 0 disables it.
//! `--dummy-player` lists the virtual player Dummy in a lobby without humans; the first human who joins sees Dummy
//! say `hf!` and leave.
//! `--asset-proxy` lets web clients download the game content through the server's WebTransport path `/assets`
//! (`asset_proxy`).
//! `--relay` lets web clients join game servers that browsers cannot reach, such as OpenRA servers, through the
//! server's WebTransport path `/relay/<ip>:<port>`, but only servers that the master server lists (`relay`). The
//! WebTransport endpoint stays open from one Server object to the next, so relayed games keep running.
//! `--map-repository <url>` sets the map repository from which the server downloads a map that an admin chooses and
//! that it does not have, `https://resource.openra.net/map/` by default; an empty URL disables the downloads.
//! SIGTERM, SIGINT and SIGHUP end the server like the end of a dependent server's game, which closes the WebTransport
//! sessions, so their clients notice at once; a second signal exits at once.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rustora_core::log_channels;
use rustora_server::host::Host;
use rustora_server_core::mod_info::ServerMod;
use rustora_server_core::server::{LocalConnector, ServerSettings, ServerType};

/// The start of the line that announces the port.
const LISTENING_ON_PORT: &str = "Listening on port ";

fn usage(problem: &str) -> ! {
    eprintln!("{problem}");
    eprintln!(
        "usage: rustora-server [--engine-dir <dir>] [--support-dir <dir>] [--mod ra] [--map <uid or file>] [--map-package <path>] [--port 443] \
         [--name <text>] [--password <text>] [--seed <int>] [--dependent] \
         [--enable-singleplayer] [--enable-sync-reports] [--disable-geoip] [--advertise-online] [--discover-nat-devices] [--require-authentication] [--profile-whitelist <id,id>] \
         [--profile-blacklist <id,id>] [--player-profile-url <url>] [--server-advertise-url <url>] \
         [--idle-timeout <seconds>] [--dummy-player] [--disable-irc-advertisement] [--disable-web-transport] [--web-transport-certificate <pem> --web-transport-key <pem>] [--asset-proxy] [--relay] [--map-repository <url>]"
    );
    std::process::exit(2);
}

fn parse_ids(text: &str) -> Vec<i32> {
    text.split(',')
        .map(|s| s.trim().parse().unwrap_or_else(|_| usage("invalid profile id")))
        .collect()
}

/// Prints `Listening on port <port>` once the server accepts players, so a process that starts it with `--port 0`
/// learns the port and knows that the server is ready. The server log gets the line too.
fn announce_port(port: u16) {
    use std::io::Write;
    log::info!(target: "server", "{LISTENING_ON_PORT}{port}");
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{LISTENING_ON_PORT}{port}");
    let _ = out.flush();
}

/// Exits the process once standard input reaches its end, which happens when the parent process is gone.
fn exit_on_stdin_close() {
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        log::logger().flush();
        std::process::exit(0);
    });
}

/// Ends the running Server object on SIGTERM, SIGINT or SIGHUP and sets `terminating`. Without a running Server object,
/// or on a second signal, the process exits at once.
fn shut_down_on_signals(running: Arc<Mutex<Option<LocalConnector>>>, terminating: Arc<AtomicBool>) {
    let installed = ctrlc::set_handler(move || {
        let connector = running.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match connector {
            Some(connector) if !terminating.swap(true, Ordering::Relaxed) => {
                log::info!(target: "server", "Shutting down on a termination signal...");
                connector.shutdown();
            }
            connector => {
                log::logger().flush();
                std::process::exit(if connector.is_some() { 1 } else { 0 });
            }
        }
    });
    if let Err(e) = installed {
        log::warn!(target: "server", "No graceful shutdown on termination signals: {e}");
    }
}

/// rustora: the port of the HTTPS default, so web clients behind firewalls that allow only it reach the server. OpenRA
/// servers use 1234.
const DEFAULT_PORT: u16 = 443;

fn main() {
    let mut engine = None;
    let mut support = None;
    let mut mod_id = "ra".to_string();
    let mut map_packages = Vec::new();
    let mut settings = ServerSettings {
        listen_port: DEFAULT_PORT,
        map_repository: Some(rustora_net::web::MAP_REPOSITORY_URL.to_string()),
        ..ServerSettings::default()
    };
    let mut certificate = None;
    let mut key = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage(&format!("{a} needs a value")));
        match a.as_str() {
            "--engine-dir" => engine = Some(PathBuf::from(value())),
            "--support-dir" => support = Some(value()),
            "--mod" => mod_id = value(),
            "--map" => settings.map = Some(value()),
            "--map-package" => map_packages.push(value()),
            "--port" => settings.listen_port = value().parse().unwrap_or_else(|_| usage("invalid port")),
            "--name" => settings.name = value(),
            "--password" => settings.password = value(),
            "--seed" => settings.seed = Some(value().parse().unwrap_or_else(|_| usage("invalid seed"))),
            "--enable-singleplayer" => settings.enable_singleplayer = true,
            "--dependent" => {
                settings.server_type = ServerType::Multiplayer;
                exit_on_stdin_close();
            }
            "--enable-sync-reports" => settings.enable_sync_reports = true,
            "--disable-geoip" => settings.enable_geoip = false,
            "--advertise-online" => settings.advertise_online = true,
            "--discover-nat-devices" => settings.discover_nat_devices = true,
            "--require-authentication" => settings.require_authentication = true,
            "--profile-whitelist" => settings.profile_id_whitelist = parse_ids(&value()),
            "--profile-blacklist" => settings.profile_id_blacklist = parse_ids(&value()),
            "--player-profile-url" => settings.player_profile_url = value(),
            "--server-advertise-url" => settings.server_advertise_url = value(),
            "--idle-timeout" => {
                let seconds: u64 = value().parse().unwrap_or_else(|_| usage("invalid idle timeout"));
                settings.idle_timeout = seconds * 1000;
            }
            "--dummy-player" => settings.dummy_player = true,
            "--disable-irc-advertisement" => settings.irc_advertisement = false,
            "--disable-web-transport" => settings.enable_web_transport = false,
            "--web-transport-certificate" => certificate = Some(PathBuf::from(value())),
            "--web-transport-key" => key = Some(PathBuf::from(value())),
            "--asset-proxy" => settings.asset_proxy = true,
            "--relay" => settings.relay = true,
            "--map-repository" => settings.map_repository = Some(value()).filter(|url| !url.is_empty()),
            _ => usage(&format!("unknown argument {a}")),
        }
    }
    settings.web_transport_certificate = match (certificate, key) {
        (Some(certificate), Some(key)) => Some((certificate, key)),
        (None, None) => None,
        _ => usage("--web-transport-certificate and --web-transport-key go together"),
    };
    let engine = engine
        .or_else(rustora_fs::Platform::find_engine_dir)
        .unwrap_or_else(|| usage("no RA mod data (mods/ra/mod.yaml) found next to the executable; pass --engine-dir"));
    let support = support.unwrap_or_else(|| rustora_fs::Platform::user_support_dir(&engine).to_string_lossy().into_owned());
    settings.support_dir = PathBuf::from(&support);
    let independent = settings.server_type == ServerType::Independent;
    let channels = if independent {
        log_channels::INDEPENDENT_SERVER_CHANNELS
    } else {
        log_channels::DEPENDENT_SERVER_CHANNELS
    };
    log_channels::init(&settings.support_dir, channels);
    log_channels::install_panic_hook(&settings.support_dir);
    if independent {
        log::info!(target: "server", "Starting independent server for mod: {mod_id}");
        println!("Starting independent server for mod: {mod_id}");
    }
    let running = Arc::new(Mutex::new(None));
    let terminating = Arc::new(AtomicBool::new(false));
    shut_down_on_signals(running.clone(), terminating.clone());
    let mut web_transport = None;
    loop {
        let result = ServerMod::load(&engine, &support, &mod_id, &std::mem::take(&mut map_packages))
            .and_then(|game_mod| Host::new(settings.clone(), game_mod, web_transport.take()))
            .map(|mut host| {
                settings.listen_port = host.server.settings.listen_port;
                *running.lock().unwrap_or_else(|e| e.into_inner()) = Some(host.local_connector());
                announce_port(settings.listen_port);
                host.run();
                *running.lock().unwrap_or_else(|e| e.into_inner()) = None;
                web_transport = host.take_web_transport();
            });
        if let Err(e) = result {
            log::error!(target: "server", "server failed: {e}");
            log::logger().flush();
            eprintln!("server failed: {e}");
            std::process::exit(1);
        }
        if !independent || terminating.load(Ordering::Relaxed) {
            log::logger().flush();
            return;
        }
        log::info!(target: "server", "Starting the server for the next game...");
        println!("Starting the server for the next game...");
    }
}
