// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Port of the client side of `PlayerDatabase`: the forum profiles of registered players and the
//! icons of their badges, downloaded in the background. Unlike OpenRA, the results stay cached for the session.

use rustora_core::hash::HashMap;
use std::cell::RefCell;
use std::sync::{Arc, Mutex};

pub use rustora_client::player_profile::{PlayerBadge, PlayerProfile, parse_profile};

/// `PlayerDatabase.IconSize`.
pub const ICON_SIZE: i32 = 24;

/// A download in the background: `None` while it runs, then the body or `None` on failure.
type Download = Arc<Mutex<Option<Option<Vec<u8>>>>>;

fn start_download(url: String) -> Download {
    let result: Download = Arc::default();
    let shared = result.clone();
    rustora_core::task::spawn("player database", move || {
        let body = rustora_net::web::get_bytes(&url).inspect_err(|e| log::debug!("{e}")).ok();
        *shared.lock().expect("download lock") = Some(body);
    });
    result
}

fn finished(download: &Download) -> Option<Option<Vec<u8>>> {
    download.lock().expect("download lock").clone()
}

#[derive(Default)]
struct Database {
    profiles: HashMap<String, Download>,
    icons: HashMap<String, Download>,
}

thread_local! {
    static DATABASE: RefCell<Database> = RefCell::default();
}

/// The profile of a fingerprint: `None` while it loads, then the profile or `None` when loading failed.
pub fn profile(fingerprint: &str) -> Option<Option<PlayerProfile>> {
    let download = DATABASE.with(|d| {
        d.borrow_mut()
            .profiles
            .entry(fingerprint.to_string())
            .or_insert_with(|| start_download(format!("{}{fingerprint}", rustora_net::web::PLAYER_PROFILE_URL)))
            .clone()
    });
    let body = finished(&download)?;
    Some(body.and_then(|b| parse_profile(&String::from_utf8_lossy(&b))))
}

/// Sets the download of the profile of `fingerprint`: the finished `body`, or a running download for `None`.
#[cfg(test)]
pub(crate) fn set_profile(fingerprint: &str, body: Option<&str>) {
    let download = Arc::new(Mutex::new(body.map(|b| Some(b.as_bytes().to_vec()))));
    DATABASE.with(|d| d.borrow_mut().profiles.insert(fingerprint.to_string(), download));
}

/// `PlayerDatabase.GetIcon`: the URL and PNG data of the badge icon for the pixel density, once loaded. The density
/// follows the user interface scale.
pub fn icon(badge: &PlayerBadge, ui_scale: f32) -> Option<(String, Vec<u8>)> {
    let url = match () {
        _ if ui_scale > 2.0 && badge.icon3x.as_deref().is_some_and(|i| !i.is_empty()) => badge.icon3x.clone(),
        _ if ui_scale > 1.0 && badge.icon2x.as_deref().is_some_and(|i| !i.is_empty()) => badge.icon2x.clone(),
        _ => badge.icon.clone(),
    }?;
    let download = DATABASE.with(|d| {
        d.borrow_mut()
            .icons
            .entry(url.clone())
            .or_insert_with(|| start_download(url.clone()))
            .clone()
    });
    finished(&download)?.map(|data| (url, data))
}
