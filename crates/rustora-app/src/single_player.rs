// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The single player server of `Game.CreateLocalServer`, a Server object in the client's process, to which the client
//! connects through an in-memory pipe. Native builds host it on a thread of the client that hosts one Server object
//! after another; it loads the mod and scans the maps once, in the background from the client start on, so a single
//! player game starts without that wait. The browser has no threads: there the client steps the Server object in
//! each logic tick, and the mod loads when the first single player game starts.

use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{Sender, channel};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use web_time::Instant;

use rustora_server_core::mod_info::ServerMod;
#[cfg(not(target_arch = "wasm32"))]
use rustora_server_core::server::LocalConnector;
use rustora_server_core::server::{Server, ServerSettings};

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct StartState {
    result: Option<Result<LocalConnector, String>>,
    cancelled: bool,
}

#[cfg(not(target_arch = "wasm32"))]
/// The outcome of a server start that the host thread reports and connecting threads wait for.
#[derive(Default)]
pub struct StartedServer {
    state: Mutex<StartState>,
    ready: Condvar,
}

#[cfg(not(target_arch = "wasm32"))]
impl StartedServer {
    fn lock(&self) -> std::sync::MutexGuard<'_, StartState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reports the outcome. Returns false if the server was cancelled before it started.
    fn set(&self, result: Result<LocalConnector, String>) -> bool {
        let mut state = self.lock();
        state.result = Some(result);
        self.ready.notify_all();
        !state.cancelled
    }

    /// Waits up to `patience` for the server to accept clients.
    pub fn wait(&self, patience: Duration) -> Result<LocalConnector, String> {
        let deadline = Instant::now() + patience;
        let mut state = self.lock();
        while state.result.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("the server did not start".to_string());
            }
            state = self.ready.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        state.result.clone().unwrap_or_else(|| Err("the server did not start".to_string()))
    }

    /// Ends the server, or keeps it from running if it has not started yet.
    pub fn shutdown(&self) {
        let mut state = self.lock();
        state.cancelled = true;
        if let Some(Ok(connector)) = &state.result {
            connector.shutdown();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct Request {
    settings: ServerSettings,
    started: Arc<StartedServer>,
}

#[cfg(not(target_arch = "wasm32"))]
/// The thread that hosts the single player servers.
pub struct SinglePlayerHost {
    requests: Sender<Request>,
}

#[cfg(not(target_arch = "wasm32"))]
impl SinglePlayerHost {
    /// Starts the thread, which loads the mod `mod_id` at once.
    pub fn start(engine: &Path, support: &str, mod_id: &str) -> SinglePlayerHost {
        let (requests, received) = channel::<Request>();
        let (engine, support, mod_id) = (engine.to_path_buf(), support.to_string(), mod_id.to_string());
        let spawned = std::thread::Builder::new().name("Single player server".to_string()).spawn(move || {
            let mut game_mod = load_mod(&engine, &support, &mod_id);
            for request in received {
                let current = match game_mod.take().map_or_else(|| load_mod(&engine, &support, &mod_id), Some) {
                    Some(m) => m,
                    None => {
                        request.started.set(Err("the mod did not load".to_string()));
                        continue;
                    }
                };
                match Server::new(request.settings, current) {
                    Ok(mut server) => {
                        if request.started.set(Ok(server.local_connector())) {
                            server.run();
                        }
                        game_mod = Some(server.into_mod());
                    }
                    Err(e) => {
                        log::error!(target: "server", "The single player server failed: {e}");
                        request.started.set(Err(e));
                    }
                }
            }
        });
        if let Err(e) = spawned {
            log::error!("Cannot start the single player server thread: {e}");
        }
        SinglePlayerHost { requests }
    }

    /// Starts a server with `settings` once the previous one ended.
    pub fn start_server(&self, settings: ServerSettings) -> Arc<StartedServer> {
        let started = Arc::new(StartedServer::default());
        let request = Request {
            settings,
            started: started.clone(),
        };
        if self.requests.send(request).is_err() {
            started.set(Err("the single player server thread is gone".to_string()));
        }
        started
    }
}

/// The mod with all maps scanned, or `None` with a log line.
fn load_mod(engine: &Path, support: &str, mod_id: &str) -> Option<ServerMod> {
    match ServerMod::load(engine, support, mod_id, &[]) {
        Ok(mut game_mod) => {
            game_mod.rescan_maps();
            Some(game_mod)
        }
        Err(e) => {
            log::error!(target: "server", "The single player server cannot load the mod: {e}");
            None
        }
    }
}

/// The single player server of the browser: the Server object of the running game, which the client steps.
#[cfg(target_arch = "wasm32")]
pub struct SinglePlayerHost {
    engine: std::path::PathBuf,
    support: String,
    mod_id: String,
    /// The mod with its maps, between the Server objects.
    game_mod: Option<ServerMod>,
    server: Option<Server>,
}

#[cfg(target_arch = "wasm32")]
impl SinglePlayerHost {
    pub fn start(engine: &Path, support: &str, mod_id: &str) -> SinglePlayerHost {
        SinglePlayerHost {
            engine: engine.to_path_buf(),
            support: support.to_string(),
            mod_id: mod_id.to_string(),
            game_mod: None,
            server: None,
        }
    }

    /// Starts a Server object with `settings` in place of the running one. Loads the mod the first time.
    pub fn start_server(&mut self, settings: ServerSettings) -> Result<(), String> {
        self.shutdown();
        let game_mod = match self.game_mod.take() {
            Some(m) => m,
            None => load_mod(&self.engine, &self.support, &self.mod_id).ok_or("the mod did not load")?,
        };
        self.server = Some(Server::new(settings, game_mod)?);
        Ok(())
    }

    /// The client end of a new connection to the running Server object, which has already sent its handshake.
    pub fn connect(&mut self) -> Result<rustora_net::stream::PipeEnd, String> {
        let server = self.server.as_ref().ok_or("no single player server")?;
        let pipe = server.local_connector().connect().ok_or("the server is gone")?;
        self.step();
        Ok(pipe)
    }

    /// Handles what the clients sent and the work that is due, without waiting. Keeps the mod once the Server object
    /// has ended.
    pub fn step(&mut self) {
        if let Some(server) = &mut self.server
            && !server.step(Duration::ZERO)
        {
            self.shutdown();
        }
    }

    /// Ends the running Server object, which closes its connections.
    pub fn shutdown(&mut self) {
        if let Some(mut server) = self.server.take() {
            server.close();
            self.game_mod = Some(server.into_mod());
        }
    }
}
