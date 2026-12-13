// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora: clients in the lobby of a server query and download its maps on its asset session
//! (`docs/webtransport-protocol.md`), which OpenRA does not have. A request is the map repository's URL of a map
//! details query or a map download; the server answers it from its own map packages, or passes it on to the map
//! repository with `--asset-proxy` when it knows none of the maps.

use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rustora_net::assets::MAX_MAP_SIZE;
use rustora_net::webtransport::AssetResponse;

use crate::asset_proxy::{AssetProxy, STATUS_BUSY, STATUS_DENIED, STATUS_NOT_FOUND, STATUS_OK, write_status};

/// The most map files that the process sends at the same time.
const MAX_SENDS: usize = 10;

static SENDING: AtomicUsize = AtomicUsize::new(0);

/// The map downloads of the process so far, for unique names of their partial files in map folders that several
/// server processes share.
static DOWNLOADS: AtomicUsize = AtomicUsize::new(0);

/// The server's own answer to a map request.
pub enum Answer {
    /// The package file of the requested map.
    File(PathBuf),
    /// The map details of the known maps of a query.
    Details(String),
}

/// Answers the map request `url` of `remote` with `answer`. Without one, a server with `asset_proxy` passes the
/// request on to the map repository, and others answer [`STATUS_NOT_FOUND`].
pub fn serve(remote: SocketAddr, url: String, answer: Option<Answer>, asset_proxy: bool, response: AssetResponse) {
    match answer {
        None if asset_proxy => AssetProxy::shared().handle(remote, url, response),
        None => answer_status(response, STATUS_NOT_FOUND),
        Some(Answer::File(path)) => spawn(move || send_file(remote, &path, response)),
        Some(Answer::Details(text)) => spawn(move || {
            let mut response = response;
            let _ = write_status(&mut response, STATUS_OK, text.len() as u64).and_then(|()| response.write_all(text.as_bytes()));
        }),
    }
}

/// Answers a request that a server without `--asset-proxy` does not serve.
pub fn deny(response: AssetResponse) {
    answer_status(response, STATUS_DENIED);
}

/// Writes only `status`, on a thread, since writing a response must not happen on the WebTransport runtime.
fn answer_status(mut response: AssetResponse, status: u8) {
    spawn(move || {
        let _ = write_status(&mut response, status, 0);
    });
}

fn spawn(f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name("Map file".into()).spawn(f) {
        log::warn!(target: "server", "Map file: no thread: {e}");
    }
}

/// Counts a running send while it lives.
struct Sending;

impl Sending {
    fn reserve() -> Option<Sending> {
        let reserved = SENDING.try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MAX_SENDS).then_some(n + 1));
        reserved.is_ok().then_some(Sending)
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        SENDING.fetch_sub(1, Ordering::AcqRel);
    }
}

fn send_file(remote: SocketAddr, path: &Path, mut response: impl Write) {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let Some(_sending) = Sending::reserve() else {
        let _ = write_status(&mut response, STATUS_BUSY, 0);
        log::info!(target: "server", "Map file {name} for {remote}: busy");
        return;
    };
    let data = std::fs::read(path).map_err(|e| e.to_string()).and_then(|data| {
        if data.len() as u64 > MAX_MAP_SIZE {
            Err(format!("larger than {MAX_MAP_SIZE} bytes"))
        } else {
            Ok(data)
        }
    });
    let result = match data {
        Ok(data) => write_status(&mut response, STATUS_OK, data.len() as u64)
            .and_then(|()| response.write_all(&data))
            .map(|()| format!("sent {} bytes", data.len()))
            .unwrap_or_else(|e| format!("broke off: {e}")),
        Err(e) => {
            let _ = write_status(&mut response, STATUS_NOT_FOUND, 0);
            format!("unreadable: {e}")
        }
    };
    log::info!(target: "server", "Map file {name} for {remote}: {result}");
}

/// `MapPreview.Install` for a server: downloads the map `uid` from the map repository `repository` into the map folder
/// `folder`
/// and returns the path of the package. The file name comes from the answer, or is `<uid>.oramap` if that name is
/// taken.
pub fn download_map(repository: &str, uid: &str, folder: Option<PathBuf>) -> Result<PathBuf, String> {
    let folder = folder.ok_or("the mod has no user map folder")?;
    let url = format!("{repository}{uid}");
    let (name, data) = rustora_net::web::download_file(&url, &|_, _| {}).map_err(|e| format!("{url}: {e:?}"))?;
    if data.len() as u64 > MAX_MAP_SIZE {
        return Err(format!("{url}: {} bytes", data.len()));
    }
    let name = name
        .as_deref()
        .and_then(|n| Path::new(n).file_name()?.to_str())
        .filter(|n| n.ends_with(".oramap"))
        .map(str::to_string)
        .filter(|n| !folder.join(n).exists())
        .unwrap_or_else(|| format!("{uid}.oramap"));
    std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let n = DOWNLOADS.fetch_add(1, Ordering::Relaxed);
    let part = folder.join(format!(".{uid}.{}.{n}.part", std::process::id()));
    let path = folder.join(name);
    std::fs::write(&part, &data).map_err(|e| format!("{}: {e}", part.display()))?;
    std::fs::rename(&part, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_a_map_file_with_its_length() {
        let dir = std::env::temp_dir().join(format!("rustora-map-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.oramap");
        std::fs::write(&path, b"map data").unwrap();
        let mut response = Vec::new();
        send_file("127.0.0.1:1".parse().unwrap(), &path, &mut response);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(response[0], STATUS_OK);
        assert_eq!(u64::from_le_bytes(response[1..9].try_into().unwrap()), 8);
        assert_eq!(&response[9..], b"map data");
    }
}
