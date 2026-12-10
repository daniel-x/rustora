// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! Background jobs. Native builds run each on a thread of its own. The browser build has no threads; a job runs
//! later in the event loop of the page, so it must not wait for anything there, and its network requests fail at once
//! until they have a browser implementation.

/// Runs `job` in the background; `name` names its thread.
#[cfg(not(target_arch = "wasm32"))]
pub fn spawn(name: &str, job: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.to_string()).spawn(job) {
        log::error!("Cannot start the thread {name}: {e}");
    }
}

/// Runs `job` once the current event of the page is done.
#[cfg(target_arch = "wasm32")]
pub fn spawn(_name: &str, job: impl FnOnce() + 'static) {
    wasm_bindgen_futures::spawn_local(async move { job() });
}
