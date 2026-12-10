// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora in the browser. The page loads the files of the engine and support directories with [`add_file`] and
//! [`add_archive`], defines
//! `rustoraPersist(path, data)` to keep the changed files in the browser storage, and then calls [`run`].
#![cfg(target_arch = "wasm32")]

use std::path::Path;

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

    /// Downloads the whitelisted file at `url` through a server with an asset proxy. Calls `progress(read, total)`
    /// on the way and resolves to the bytes of the file.
    #[wasm_bindgen(js_name = rustoraFetchAsset)]
    fn fetch_asset(url: &str, progress: &Closure<dyn Fn(f64, f64)>) -> js_sys::Promise;
}

/// Carries out the downloads of the content installer with `rustoraFetchAsset` of the page.
fn fetch_through_page(url: String, progress: rustora_net::assets::Progress, done: rustora_net::assets::Done) {
    let progress = Closure::<dyn Fn(f64, f64)>::new(move |read: f64, total: f64| {
        progress(read as u64, (total > 0.0).then_some(total as u64));
    });
    let promise = fetch_asset(&url, &progress);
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
        let text = JsValue::from(format!("[{}] {}", record.target(), record.args()));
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
    rustora_app::window::run(Path::new(ENGINE_DIR), SUPPORT_DIR, None, &args);
}
