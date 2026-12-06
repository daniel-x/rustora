// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora addition: the client looks up the country of a lobby client from its anonymized address when the server
//! sends none, for example because the server has no GeoIP database.

use std::path::Path;
use std::sync::OnceLock;

use rustora_net::geoip::{DATABASE_FILE, GeoIp};
use rustora_net::session::Client;

static DATABASE: OnceLock<Option<GeoIp>> = OnceLock::new();

/// Loads the GeoIP database of `engine_dir` on a background thread. Lookups find no country until it is loaded.
pub fn initialize(engine_dir: &Path) {
    let path = engine_dir.join(DATABASE_FILE);
    let spawned = std::thread::Builder::new()
        .name("geoip".into())
        .spawn(move || DATABASE.get_or_init(|| GeoIp::load(&path)));
    if let Err(e) = spawned {
        log::info!(target: "geoip", "Failed to start loading the database: {e}");
    }
}

/// The location of `client`: the one from the server, or else the country of its anonymized address.
pub fn client_location(client: &Client) -> Option<String> {
    client.location.clone().or_else(|| {
        let database = DATABASE.get()?.as_ref()?;
        database.lookup_anonymized_country(client.anonymized_ip_address.as_deref()?)
    })
}
