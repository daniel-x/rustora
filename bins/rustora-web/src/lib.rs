// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora in the browser. The page loads the files of the engine and support directories with [`add_file`] and
//! [`add_archive`], defines `rustoraPersist(path, data)` to keep the changed files in the browser storage,
//! `rustoraFetch` for HTTP requests, `rustoraFetchAsset` for the content downloads and `rustoraTransport` for the game sessions, and then calls [`run`].
#![cfg(target_arch = "wasm32")]

use std::path::Path;

use rustora_net::webtransport::Event;
use wasm_bindgen::prelude::*;

/// The engine directory in the memory of the browser build.
const ENGINE_DIR: &str = "/engine";
/// The support directory in the memory of the browser build.
const SUPPORT_DIR: &str = "/support";

#[wasm_bindgen]
extern "C" {
    /// Writes `data` to the file at `path` in the browser storage, or removes the file without `data`.
    #[wasm_bindgen(js_name = rustoraPersist)]
    fn persist(path: &str, data: Option<Box<[u8]>>);

    /// Downloads the file at `url` through the asset session of `server` (`host:port`), or else of the first asset
    /// server of the page that delivers it. Calls `progress(read, total)` on the way and resolves to the bytes of the
    /// file.
    #[wasm_bindgen(js_name = rustoraFetchAsset)]
    fn fetch_asset(url: &str, progress: &Closure<dyn Fn(f64, f64)>, server: Option<String>) -> js_sys::Promise;

    /// Requests `url` and resolves to the body of a response with status 200.
    #[wasm_bindgen(js_name = rustoraFetch)]
    fn page_fetch(url: &str) -> js_sys::Promise;

    /// Opens a WebTransport session with a bidirectional stream and returns its id. `on_event(kind, data)` gets the
    /// bytes of the stream (kind 0), the datagrams (1) and the reason of the end (2).
    #[wasm_bindgen(js_namespace = rustoraTransport, js_name = open)]
    fn transport_open(url: &str, certificate_hash: Option<String>, on_event: &JsValue) -> u32;
    #[wasm_bindgen(js_namespace = rustoraTransport, js_name = send)]
    fn transport_send(session: u32, data: &[u8]);
    #[wasm_bindgen(js_namespace = rustoraTransport, js_name = sendDatagram)]
    fn transport_send_datagram(session: u32, data: &[u8]) -> bool;
    #[wasm_bindgen(js_namespace = rustoraTransport, js_name = maxDatagramSize)]
    fn transport_max_datagram_size(session: u32) -> u32;
    #[wasm_bindgen(js_namespace = rustoraTransport, js_name = close)]
    fn transport_close(session: u32);

    /// The text of the last paste into the page, or the last text the game copied.
    #[wasm_bindgen(js_namespace = rustoraClipboard, js_name = get)]
    fn clipboard_get() -> String;
    /// Keeps `text` for pasting, and writes it to the system clipboard where the browser allows.
    #[wasm_bindgen(js_namespace = rustoraClipboard, js_name = set)]
    fn clipboard_set(text: &str);
}

/// The clipboard of the page, `rustoraClipboard`, which gets the text of pastes into the page.
struct PageClipboard;

impl rustora_app::Clipboard for PageClipboard {
    fn get(&self) -> String {
        clipboard_get()
    }

    fn set(&self, text: &str) {
        clipboard_set(text);
    }
}

/// The WebTransport sessions of the game, which `rustoraTransport` of the page carries.
struct PageTransport;

impl rustora_net::webtransport::Page for PageTransport {
    fn open(&self, url: &str, certificate_hash: Option<&str>, mut events: Box<dyn FnMut(Event)>) -> u32 {
        let on_event = Closure::<dyn FnMut(u32, JsValue)>::new(move |kind: u32, data: JsValue| {
            events(match kind {
                0 => Event::Data(js_sys::Uint8Array::new(&data).to_vec()),
                1 => Event::Datagram(js_sys::Uint8Array::new(&data).to_vec()),
                _ => Event::Closed(data.as_string().unwrap_or_else(|| format!("{data:?}"))),
            });
        });
        transport_open(url, certificate_hash.map(str::to_string), &on_event.into_js_value())
    }

    fn send(&self, session: u32, data: &[u8]) {
        transport_send(session, data);
    }

    fn send_datagram(&self, session: u32, data: &[u8]) -> bool {
        transport_send_datagram(session, data)
    }

    fn max_datagram_size(&self, session: u32) -> usize {
        transport_max_datagram_size(session) as usize
    }

    fn close(&self, session: u32) {
        transport_close(session);
    }
}

/// Carries out the HTTP requests of the client with `rustoraFetch` of the page.
fn fetch_with_page(url: String, done: rustora_net::web::Fetched) {
    let promise = page_fetch(&url);
    wasm_bindgen_futures::spawn_local(async move {
        let result = wasm_bindgen_futures::JsFuture::from(promise).await;
        done(match result {
            Ok(bytes) => Ok(js_sys::Uint8Array::new(&bytes).to_vec()),
            Err(e) => Err(format!("{url}: {}", e.as_string().unwrap_or_else(|| format!("{e:?}")))),
        });
    });
}

/// Carries out the downloads of the content installer and the maps with `rustoraFetchAsset` of the page.
fn fetch_through_page(server: Option<String>, url: String, progress: rustora_net::assets::Progress, done: rustora_net::assets::Done) {
    let progress = Closure::<dyn Fn(f64, f64)>::new(move |read: f64, total: f64| {
        progress(read as u64, (total > 0.0).then_some(total as u64));
    });
    let promise = fetch_asset(&url, &progress, server);
    wasm_bindgen_futures::spawn_local(async move {
        let result = wasm_bindgen_futures::JsFuture::from(promise).await;
        drop(progress);
        done(match result {
            Ok(bytes) => Ok(js_sys::Uint8Array::new(&bytes).to_vec()),
            Err(e) => Err(e.as_string().unwrap_or_else(|| format!("{e:?}"))),
        });
    });
}

/// Writes the log records to the console of the browser.
struct ConsoleLogger;

impl log::Log for ConsoleLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let text = JsValue::from(format!(
            "[{}] [{}] {}",
            rustora_core::log_channels::utc_timestamp(),
            record.target(),
            record.args()
        ));
        match record.level() {
            log::Level::Error => web_sys::console::error_1(&text),
            log::Level::Warn => web_sys::console::warn_1(&text),
            _ => web_sys::console::log_1(&text),
        }
    }

    fn flush(&self) {}
}

/// Sets up the console log and the panic report.
#[wasm_bindgen(start)]
fn start() {
    static LOGGER: ConsoleLogger = ConsoleLogger;
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(log::LevelFilter::Info));
    std::panic::set_hook(Box::new(|info| web_sys::console::error_1(&JsValue::from(info.to_string()))));
}

/// Mixes the game audio for an audio output of the page at `sample_rate` instead of cpal's WebAudio stream. Called
/// before [`run`].
#[wasm_bindgen]
pub fn set_audio_output(sample_rate: u32) {
    rustora_audio::set_page_output(sample_rate);
}

/// Fills `out` with the next interleaved samples of `channels` channels of the game audio.
#[wasm_bindgen]
pub fn mix_audio(out: &mut [f32], channels: u32) {
    rustora_audio::mix_page(out, channels as usize);
}

/// Adds a file below the engine directory (`/engine/...`) or the support directory (`/support/...`).
#[wasm_bindgen]
pub fn add_file(path: &str, data: Vec<u8>) {
    rustora_core::disk::insert(path, data);
}

/// Adds the files of the zip archive `data` below the directory `dir`. Returns the count of the files.
#[wasm_bindgen]
pub fn add_archive(dir: &str, data: Vec<u8>) -> Result<u32, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(data)).map_err(|e| e.to_string())?;
    let mut count = 0;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let Some(name) = entry.enclosed_name().filter(|_| entry.is_file()) else {
            continue;
        };
        let mut content = Vec::with_capacity(entry.size() as usize);
        std::io::Read::read_to_end(&mut entry, &mut content).map_err(|e| e.to_string())?;
        rustora_core::disk::insert(Path::new(dir).join(name), content);
        count += 1;
    }
    Ok(count)
}

/// Starts the client with the command line arguments `args`. It runs in the event loop of the page.
#[wasm_bindgen]
pub fn run(args: Vec<String>) {
    rustora_core::disk::set_persist(Box::new(|path: &Path, change| {
        let data = match change {
            rustora_core::disk::Change::Write(data) => Some(data.into()),
            rustora_core::disk::Change::Remove => None,
        };
        persist(&path.to_string_lossy(), data);
    }));
    rustora_net::assets::set_fetcher(std::rc::Rc::new(fetch_through_page));
    rustora_net::web::set_fetcher(std::rc::Rc::new(fetch_with_page));
    rustora_net::webtransport::set_page(std::rc::Rc::new(PageTransport));
    rustora_app::set_page_clipboard(std::rc::Rc::new(PageClipboard));
    rustora_app::window::run(Path::new(ENGINE_DIR), SUPPORT_DIR, None, &args);
}
