// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! OpenRA network protocol: order packets, replays and the lobby session.

pub mod assets;
pub mod beacon;
pub mod binary;
pub mod compact;
pub mod extensions;
pub mod game_save;
pub mod game_server;
pub mod geoip;
pub mod handshake;
pub mod irc;
pub mod irc_games;
pub mod lobby_setup;
pub mod order;
pub mod session;
pub mod stream;
pub mod web;
#[cfg(not(target_arch = "wasm32"))]
pub mod webtransport;
#[cfg(target_arch = "wasm32")]
#[path = "webtransport_web.rs"]
pub mod webtransport;

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
