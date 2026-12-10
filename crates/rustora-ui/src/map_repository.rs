// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The remote parts of `MapCache.QueryRemoteMapDetails` and `MapPreview.Install`. Worker threads make the HTTP
//! requests, and `poll` applies their results to the map cache on the UI thread.

use rustora_core::hash::{HashMap, HashSet};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use rustora_client::map_cache::{MapCache, MapStatus};
use rustora_core::miniyaml::MiniYaml;
use rustora_net::web;

use rustora_net::assets::{self, AssetEndpoint};

use crate::logic::services;
use crate::net::{ConnectionState, Net, NetState};
use crate::widget::Ui;

/// `MapCache.QueryRemoteMapDetails` asks for at most this many maps per request.
const QUERY_BATCH_SIZE: usize = 50;
/// How long a request to the asset session of the game server may take.
#[cfg(not(target_arch = "wasm32"))]
const SERVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

enum Event {
    Details {
        batch: Vec<String>,
        result: Result<String, String>,
    },
    Progress {
        uid: String,
        bytes: i64,
        percentage: i32,
    },
    Downloaded {
        uid: String,
        result: Result<(String, Vec<u8>), String>,
    },
}

/// The client of the map repository of `WebServices`.
pub struct MapRepository {
    url: String,
    sender: Sender<Event>,
    receiver: Receiver<Event>,
    on_installed: RefCell<HashMap<String, Vec<Box<dyn FnOnce(&mut Ui)>>>>,
}

impl Default for MapRepository {
    fn default() -> Self {
        MapRepository::new(web::MAP_REPOSITORY_URL)
    }
}

impl MapRepository {
    pub fn new(url: &str) -> MapRepository {
        let (sender, receiver) = channel();
        MapRepository {
            url: url.to_string(),
            sender,
            receiver,
            on_installed: RefCell::default(),
        }
    }

    /// `QueryRemoteMapDetails`: asks for the details of the maps among `uids` that are unavailable. rustora: a client
    /// connected to a server with an asset session asks that server, which answers from its own maps.
    pub fn query<'a>(&self, maps: &RefCell<MapCache>, net: &Net, uids: impl IntoIterator<Item = &'a str>) {
        let mut cache = maps.borrow_mut();
        let mut seen = HashSet::default();
        let query: Vec<String> = uids
            .into_iter()
            .filter(|uid| seen.insert(*uid))
            .filter(|uid| cache.entry(uid).status == MapStatus::Unavailable)
            .map(str::to_string)
            .collect();
        if query.is_empty() {
            return;
        }
        for uid in &query {
            cache.update_remote_search(uid, MapStatus::Searching, None);
        }
        let server = game_server(&net.borrow());
        for batch in query.chunks(QUERY_BATCH_SIZE) {
            let (sender, batch) = (self.sender.clone(), batch.to_vec());
            let path = format!("hash/{}/yaml", batch.join(","));
            request(server.clone(), &self.url, path, None, move |result| {
                let result = result.map(|(_, body)| String::from_utf8_lossy(&body).into_owned());
                if let Err(e) = &result {
                    log::debug!("Remote map query failed with error: {e}");
                }
                let _ = sender.send(Event::Details { batch, result });
            });
        }
    }

    /// `MapPreview.Install`: downloads the map `uid` and runs `on_success` after it is installed. rustora: a client
    /// connected to a server with an asset session downloads the map from that server.
    pub fn install(&self, ui: &Ui, uid: &str, on_success: Option<Box<dyn FnOnce(&mut Ui)>>) {
        let services = services(ui);
        if !services.settings.borrow().game.allow_downloading {
            return;
        }
        let mut cache = services.maps.borrow_mut();
        if !matches!(cache.entry(uid).status, MapStatus::DownloadError | MapStatus::DownloadAvailable) {
            return;
        }
        cache.update(uid, |p| {
            p.status = MapStatus::Downloading;
            p.download_bytes = 0;
            p.download_percentage = 0;
        });
        if let Some(on_success) = on_success {
            self.on_installed.borrow_mut().entry(uid.to_string()).or_default().push(on_success);
        }
        let (sender, uid) = (self.sender.clone(), uid.to_string());
        let (progress_sender, progress_uid) = (sender.clone(), uid.clone());
        let last = std::sync::Mutex::new((-1i64, -1i32));
        let progress: Progress = Arc::new(move |received: u64, total: Option<u64>| {
            let bytes = total.unwrap_or(0) as i64;
            let percentage = total.filter(|&t| t > 0).map_or(0, |t| (received * 100 / t) as i32);
            let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
            if std::mem::replace(&mut *last, (bytes, percentage)) != (bytes, percentage) {
                let _ = progress_sender.send(Event::Progress {
                    uid: progress_uid.clone(),
                    bytes,
                    percentage,
                });
            }
        });
        let server = game_server(&services.net.borrow());
        request(server, &self.url, uid.clone(), Some(progress), move |result| {
            let result = result.map(|(filename, data)| (filename.unwrap_or_else(|| format!("{uid}.oramap")), data));
            let _ = sender.send(Event::Downloaded { uid, result });
        });
    }

    /// Applies the finished requests to the map cache.
    pub fn poll(ui: &mut Ui) {
        let services = services(ui);
        let repository = services.map_repository.clone();
        while let Ok(event) = repository.receiver.try_recv() {
            match event {
                Event::Details { batch, result } => {
                    let mut cache = services.maps.borrow_mut();
                    let nodes = result.and_then(|text| MiniYaml::from_str(&text, "map repository", true).map_err(|e| e.to_string()));
                    match nodes {
                        Ok(nodes) => {
                            for node in &nodes {
                                cache.update_remote_search(&node.key, MapStatus::DownloadAvailable, Some(&node.value));
                                ui.assets.borrow_mut().minimaps.remove(&node.key);
                            }
                        }
                        Err(e) => log::debug!("Remote map query failed with error: {e}"),
                    }
                    for uid in &batch {
                        if cache.entry(uid).status != MapStatus::DownloadAvailable {
                            cache.update_remote_search(uid, MapStatus::Unavailable, None);
                        }
                    }
                }
                Event::Progress { uid, bytes, percentage } => {
                    services.maps.borrow_mut().update(&uid, |p| {
                        p.download_bytes = bytes;
                        p.download_percentage = percentage;
                    });
                }
                Event::Downloaded { uid, result } => {
                    let installed = result.and_then(|(filename, data)| {
                        services
                            .maps
                            .borrow_mut()
                            .install(&uid, &filename, &data)
                            .map_err(|e| e.to_string())
                    });
                    ui.assets.borrow_mut().minimaps.remove(&uid);
                    let callbacks = repository.on_installed.borrow_mut().remove(&uid).unwrap_or_default();
                    match installed {
                        Ok(()) => {
                            for callback in callbacks {
                                callback(ui);
                            }
                        }
                        Err(e) => {
                            log::debug!("Map installation failed with error: {e}");
                            services.maps.borrow_mut().update(&uid, |p| p.status = MapStatus::DownloadError);
                        }
                    }
                }
            }
        }
    }
}

/// The asset session of the server that the client is connected to, which answers the map queries and map downloads
/// of its lobby.
fn game_server(net: &NetState) -> Option<AssetEndpoint> {
    (net.connection_state == ConnectionState::Connected)
        .then(|| net.asset_endpoint.clone())
        .flatten()
}

/// Reports the bytes read so far and the size of the file, if known.
type Progress = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

/// The body of an answer and, for a map download from the repository on the desktop, the file name of the map.
type Fetched = Result<(Option<String>, Vec<u8>), String>;

/// Requests `path` below the map repository: from the asset session of `server`, and from the repository at
/// `repository` without a server or when the server fails, e.g. a server that serves no maps. A request with
/// `progress` is a map download.
#[cfg(not(target_arch = "wasm32"))]
fn request(
    server: Option<AssetEndpoint>,
    repository: &str,
    path: String,
    progress: Option<Progress>,
    done: impl FnOnce(Fetched) + Send + 'static,
) {
    let url = format!("{repository}{path}");
    rustora_core::task::spawn("map repository", move || {
        let from_server = server.map(|server| {
            let request = format!("{}{path}", assets::MAP_REPOSITORY);
            let certificate_hash = server.certificate_hash.as_deref();
            rustora_net::webtransport::request_asset(&server.host, server.port, certificate_hash, &request, SERVER_TIMEOUT)
                .and_then(|response| assets::parse_response(&response))
                .map(|data| (None, data))
                .inspect_err(|e| log::info!("The game server {} has no answer to {request}: {e}", server.address()))
        });
        let result = match (from_server, progress) {
            (Some(Ok(answer)), _) => Ok(answer),
            (_, Some(progress)) => match web::download_file(&url, &|received, total| progress(received, total)) {
                Ok((Some(filename), data)) => Ok((Some(filename), data)),
                Ok((None, _)) => Err(format!("{url}: map not found")),
                Err(e) => Err(format!("{url}: {e:?}")),
            },
            (_, None) => web::get(&url).map(|text| (None, text.into_bytes())),
        };
        done(result);
    });
}

/// Requests `path` below the map repository: from the asset session of `server`, and from the repository at
/// `repository` without a server or when the server fails, e.g. a server that serves no maps. A browser cannot read
/// the file name of a download from another site.
#[cfg(target_arch = "wasm32")]
fn request(
    server: Option<AssetEndpoint>,
    repository: &str,
    path: String,
    progress: Option<Progress>,
    done: impl FnOnce(Fetched) + Send + 'static,
) {
    let progress: Progress = progress.unwrap_or_else(|| Arc::new(|_, _| {}));
    let boxed = |progress: &Progress| -> assets::Progress {
        let progress = progress.clone();
        Box::new(move |received, total| progress(received, total))
    };
    let done = move |result: Result<Vec<u8>, String>| done(result.map(|data| (None, data)));
    let url = format!("{repository}{path}");
    match server {
        Some(server) => {
            let request = format!("{}{path}", assets::MAP_REPOSITORY);
            let address = server.address();
            let fallback = boxed(&progress);
            let on_answer = move |result: Result<Vec<u8>, String>| match result {
                Ok(data) => done(Ok(data)),
                Err(e) => {
                    log::info!("The game server {address} has no answer to {path}: {e}");
                    fetch_from_repository(url, fallback, done);
                }
            };
            assets::fetch_from(server.address(), request, boxed(&progress), Box::new(on_answer));
        }
        None => fetch_from_repository(url, boxed(&progress), done),
    }
}

/// Requests `url` of the map repository from a browser. The repository allows other sites; if the request still
/// fails, a server with an asset proxy fetches it. Only the server reports `progress`. A browser cannot read the
/// file name of a download from another site.
#[cfg(target_arch = "wasm32")]
fn fetch_from_repository(url: String, progress: rustora_net::assets::Progress, done: impl FnOnce(Result<Vec<u8>, String>) + 'static) {
    let fallback = url.clone();
    web::fetch(url, move |direct| match direct {
        Ok(data) => done(Ok(data)),
        Err(e) => {
            log::info!("{e}; asking a server with an asset proxy");
            rustora_net::assets::fetch(fallback, progress, Box::new(done));
        }
    });
}
