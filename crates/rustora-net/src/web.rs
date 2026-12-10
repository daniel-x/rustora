// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! HTTP access to the OpenRA web services (`WebServices`, `PlayerDatabase`).

#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Write};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

/// `WebServices.ServerList`.
pub const SERVER_LIST_URL: &str = "https://master.openra.net/games";
/// `WebServices.ServerAdvertise`.
pub const SERVER_ADVERTISE_URL: &str = "https://master.openra.net/ping";
/// `WebServices.MapRepository`.
pub const MAP_REPOSITORY_URL: &str = "https://resource.openra.net/map/";
/// `PlayerDatabase.Profile`.
pub const PLAYER_PROFILE_URL: &str = "https://forum.openra.net/openra/info/";

#[cfg(not(target_arch = "wasm32"))]
const TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(not(target_arch = "wasm32"))]
fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into()
}

#[cfg(not(target_arch = "wasm32"))]
/// The response body of a GET request.
pub fn get(url: &str) -> Result<String, String> {
    let mut response = agent().get(url).call().map_err(|e| format!("{url}: {e}"))?;
    response.body_mut().read_to_string().map_err(|e| format!("{url}: {e}"))
}

#[cfg(not(target_arch = "wasm32"))]
/// The response body of a GET request with status 200, as bytes.
pub fn get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut response = agent().get(url).call().map_err(|e| format!("{url}: {e}"))?;
    if response.status() != 200 {
        return Err(format!("{url}: status {}", response.status()));
    }
    response.body_mut().read_to_vec().map_err(|e| format!("{url}: {e}"))
}

#[cfg(not(target_arch = "wasm32"))]
/// Streams the response body of a GET request to `output`. `on_progress` receives the bytes read so far and the total
/// when the server sends it. Returns an error for a status other than 200 and when `cancelled` gets set. The time limit
/// covers only the connection, because the transfer of a large file takes as long as it takes.
pub fn download(
    url: &str,
    output: &mut dyn Write,
    cancelled: &AtomicBool,
    on_progress: &dyn Fn(u64, Option<u64>),
) -> Result<(), DownloadError> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let mut response = agent.get(url).call().map_err(|e| DownloadError::Failed(format!("{url}: {e}")))?;
    if response.status() != 200 {
        return Err(DownloadError::Status(response.status().as_u16()));
    }
    let total = response.body().content_length();
    let mut reader = response.body_mut().with_config().limit(u64::MAX).reader();
    let mut buffer = vec![0u8; 1 << 16];
    let mut received = 0u64;
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err(DownloadError::Cancelled);
        }
        let read = reader.read(&mut buffer).map_err(|e| DownloadError::Failed(format!("{url}: {e}")))?;
        if read == 0 {
            return Ok(());
        }
        output
            .write_all(&buffer[..read])
            .map_err(|e| DownloadError::Failed(e.to_string()))?;
        received += read as u64;
        on_progress(received, total);
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// The request of `MapPreview.Install`: the body of a GET request with the file name of its `Content-Disposition`
/// header. `on_progress` receives the bytes read so far and the total when the server sends it.
pub fn download_file(url: &str, on_progress: &dyn Fn(u64, Option<u64>)) -> Result<(Option<String>, Vec<u8>), DownloadError> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let mut response = agent.get(url).call().map_err(|e| DownloadError::Failed(format!("{url}: {e}")))?;
    if response.status() != 200 {
        return Err(DownloadError::Status(response.status().as_u16()));
    }
    let filename = response
        .headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .and_then(content_disposition_filename);
    let total = response.body().content_length();
    let mut reader = response.body_mut().with_config().limit(u64::MAX).reader();
    let mut data = Vec::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = reader.read(&mut buffer).map_err(|e| DownloadError::Failed(format!("{url}: {e}")))?;
        if read == 0 {
            return Ok((filename, data));
        }
        data.extend_from_slice(&buffer[..read]);
        on_progress(data.len() as u64, total);
    }
}

/// The `filename` parameter of a `Content-Disposition` header value.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn content_disposition_filename(value: &str) -> Option<String> {
    value.split(';').find_map(|part| {
        let (key, name) = part.trim().split_once('=')?;
        let name = name.trim().trim_matches('"');
        (key.trim().eq_ignore_ascii_case("filename") && !name.is_empty()).then(|| name.to_string())
    })
}

/// The ways `download` fails.
#[derive(Debug, PartialEq, Eq)]
pub enum DownloadError {
    Cancelled,
    Status(u16),
    Failed(String),
}

#[cfg(not(target_arch = "wasm32"))]
/// The response body of a POST request.
pub fn post(url: &str, body: &str) -> Result<String, String> {
    let mut response = agent().post(url).send(body).map_err(|e| format!("{url}: {e}"))?;
    response.body_mut().read_to_string().map_err(|e| format!("{url}: {e}"))
}

/// The blocking requests are not available in a browser, which only fetches asynchronously. They fail there.
#[cfg(target_arch = "wasm32")]
mod unavailable {
    use std::io::Write;
    use std::sync::atomic::AtomicBool;

    use super::DownloadError;

    const UNAVAILABLE: &str = "no blocking HTTP requests in a browser";

    pub fn get(url: &str) -> Result<String, String> {
        Err(format!("{url}: {UNAVAILABLE}"))
    }

    pub fn get_bytes(url: &str) -> Result<Vec<u8>, String> {
        Err(format!("{url}: {UNAVAILABLE}"))
    }

    pub fn download(
        url: &str,
        _output: &mut dyn Write,
        _cancelled: &AtomicBool,
        _on_progress: &dyn Fn(u64, Option<u64>),
    ) -> Result<(), DownloadError> {
        Err(DownloadError::Failed(format!("{url}: {UNAVAILABLE}")))
    }

    pub fn download_file(url: &str, _on_progress: &dyn Fn(u64, Option<u64>)) -> Result<(Option<String>, Vec<u8>), DownloadError> {
        Err(DownloadError::Failed(format!("{url}: {UNAVAILABLE}")))
    }

    pub fn post(url: &str, _body: &str) -> Result<String, String> {
        Err(format!("{url}: {UNAVAILABLE}"))
    }
}

#[cfg(target_arch = "wasm32")]
pub use unavailable::*;

/// Takes the body of a response with status 200, or the reason of the failure.
#[cfg(not(target_arch = "wasm32"))]
pub type Fetched = Box<dyn FnOnce(Result<Vec<u8>, String>) + Send>;
/// Takes the body of a response with status 200, or the reason of the failure; the page calls it on its thread.
#[cfg(target_arch = "wasm32")]
pub type Fetched = Box<dyn FnOnce(Result<Vec<u8>, String>)>;

/// Requests `url` in the background and passes the body of a response with status 200 to `done`.
#[cfg(not(target_arch = "wasm32"))]
pub fn fetch(url: String, done: impl FnOnce(Result<Vec<u8>, String>) + Send + 'static) {
    rustora_core::task::spawn("web request", move || done(get_bytes(&url)));
}

#[cfg(target_arch = "wasm32")]
pub use page_fetch::*;

/// The requests of a browser build, which the page carries out with `fetch`.
#[cfg(target_arch = "wasm32")]
mod page_fetch {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::Fetched;

    /// Requests a URL and calls back with the body.
    pub type Fetcher = Rc<dyn Fn(String, Fetched)>;

    thread_local! {
        static FETCHER: RefCell<Option<Fetcher>> = const { RefCell::new(None) };
    }

    /// Sets how the page requests URLs.
    pub fn set_fetcher(fetcher: Fetcher) {
        FETCHER.with_borrow_mut(|f| *f = Some(fetcher));
    }

    /// Requests `url` through the page and passes the body of a response with status 200 to `done`.
    pub fn fetch(url: String, done: impl FnOnce(Result<Vec<u8>, String>) + 'static) {
        match FETCHER.with_borrow(Clone::clone) {
            Some(fetcher) => fetcher(url, Box::new(done)),
            None => done(Err(format!("{url}: the page offers no requests"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::content_disposition_filename;

    #[test]
    fn reads_the_content_disposition_filename() {
        assert_eq!(
            content_disposition_filename("attachment; filename=\"a b.oramap\"").as_deref(),
            Some("a b.oramap")
        );
        assert_eq!(
            content_disposition_filename("attachment; filename=x.oramap").as_deref(),
            Some("x.oramap")
        );
        assert_eq!(
            content_disposition_filename("attachment; filename = a-1.oramap").as_deref(),
            Some("a-1.oramap")
        );
        assert_eq!(content_disposition_filename("attachment"), None);
    }
}
